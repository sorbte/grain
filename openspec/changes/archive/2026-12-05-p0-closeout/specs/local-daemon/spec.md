# Spec Delta

## ADDED Requirements

### Requirement: Startup reconciliation watchdog
If startup recovery/reconciliation cannot complete within `daemon.startTimeoutSeconds`, the daemon SHALL transition to `degraded` with `ready=false` and `indexReady=false`, reject business writes with `E_BUSY` while serving documented reads from the previous state, and expose an actionable repair command through health/status/doctor. It MUST NOT remain `ready` indefinitely while reconciliation is stuck.

#### Scenario: Stuck startup reconciliation
- **WHEN** startup reconciliation does not finish within `daemon.startTimeoutSeconds`
- **THEN** `/health` reports `state=degraded` with `ready=false`/`indexReady=false`, business writes return `E_BUSY`, and `doctor` names the repair action
- **AND** no second writer is started and already-running reads keep serving the previous state

#### Scenario: Reconciliation completes within budget
- **WHEN** startup reconciliation completes before the timeout
- **THEN** the daemon remains ready with `indexReady=true` and writes are accepted normally

### Requirement: Windows local IPC transport
On Windows, local IPC SHALL use loopback TCP authenticated with the permission-restricted token from `.grain/token`; AF_UNIX is not part of the P0 Windows contract. On Linux, local IPC SHALL use a `0600` AF_UNIX socket with same-uid peer identity. The active transport SHALL be recorded in `daemon.json.ipcMode`, and unauthenticated or unknown IPC requests SHALL fail with `E_AUTH`/`E_UNSUPPORTED` without executing business work.

#### Scenario: Windows IPC
- **WHEN** a Windows daemon starts normally
- **THEN** `daemon.json.ipcMode=http` is recorded and CLI read/write/management calls work over loopback TCP with the token
- **AND** a connection without the correct token cannot execute any IPC method and receives `E_AUTH`

#### Scenario: Linux IPC
- **WHEN** a Linux daemon starts normally
- **THEN** `.grain/ipc.sock` has `0600` permissions, requests from a different uid are rejected, and CLI calls work over the socket
