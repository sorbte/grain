# sync Specification

## Purpose
Defines the observable contract for the optional git sync backend: initialization and tracked scope, git invocation discipline, local commit and interval scheduling, SSH host trust, pull window and crash convergence, conflict handling, status/doctor surfaces, and cross-platform process/byte behavior.

## Requirements

### Requirement: Backend selection and repository initialization
The system SHALL support `sync.backend=none` (default) and `sync.backend=git`. With `none` it MUST NOT start any git subprocess, MUST return the documented "not configured" status, and MUST NOT fail other commands. `sync init --remote <url>` SHALL idempotently make the data directory the main repository, persist `sync.backend=git` and the remote, ensure the root `.gitattributes` contains exactly the `* text eol=lf` line (appending without overwriting the user's other lines), and keep `.grain/` ignored through the existing root `.gitignore`. Only `.gitignore`, `.gitattributes`, `notes/` and `secrets/` (including `secrets/.vault/`) SHALL be tracked; `.grain/` MUST never be committed. Re-running `sync init` with the same remote SHALL make no duplicate changes and exit 0.

#### Scenario: Default backend starts no git process
- **WHEN** the daemon runs with the default `sync.backend=none`
- **THEN** no git executable is spawned for any command, `sync status` reports the backend as `none` and a not-configured state, and notes/index/MCP commands are unaffected

#### Scenario: Init is idempotent and preserves user attributes
- **WHEN** `grain sync init --remote <url>` runs twice against a data directory whose `.gitattributes` already contains a user line
- **THEN** the remote and backend are configured once, the user line is preserved, `* text eol=lf` exists exactly once, and the second run exits 0 without further changes

#### Scenario: Missing remote is a usage error
- **WHEN** `grain sync init` runs without `--remote` while the backend is `none`
- **THEN** it exits 2 with `E_INVALID` and does not create or modify a repository

### Requirement: Git invocation discipline
Every git subprocess SHALL run with a fixed identity injected through environment variables (`GIT_AUTHOR_NAME/EMAIL`, `GIT_COMMITTER_NAME/EMAIL`) and MUST NOT read or write the user's global identity configuration. Every invocation SHALL pass `-c core.autocrlf=false -c core.eol=lf -c core.safecrlf=false -c core.quotepath=false`, and SHALL run non-interactively with stdin closed, with `GIT_TERMINAL_PROMPT=0`, `GIT_ASKPASS=` empty, and a fixed `GIT_SSH_COMMAND` that uses `BatchMode=yes`, `StrictHostKeyChecking=yes` and `UserKnownHostsFile=<data-dir>/.grain/known_hosts`. Diagnostic stdout/stderr SHALL each be capped at 1 MiB, drained after truncation, redacted before logging, and MUST NOT contain credentials or file bodies; a truncated diagnostic stream SHALL NOT be parsed as a complete record. Machine-readable output (the changed/tracked path lists used for convergence) SHALL be streamed and parsed incrementally instead of going through the 1 MiB diagnostic buffer, with documented bounds (at most 200000 paths, at most 64 MiB accumulated path bytes, each path at most 4096 bytes); exceeding a bound SHALL fail with `E_IO` and `context.reason: paths_overflow` without applying a partial convergence, while stderr remains capped. Each operation SHALL be bounded by `sync.opTimeoutSeconds`; on timeout the whole process tree SHALL be terminated, not just the direct child.

#### Scenario: Missing global git identity does not fail a commit
- **WHEN** the host has no `user.name`/`user.email` configured and a tracked write triggers the quiet commit
- **THEN** the commit succeeds with the injected `Grain <grain@localhost>` identity and the user's global config is unchanged

#### Scenario: Large path lists are streamed, not truncated
- **WHEN** a pull or status operation reports 50,000 changed paths
- **THEN** every path is collected without the 1 MiB diagnostic truncation, the collection stays within the documented bounds, and convergence processes the complete set

#### Scenario: Path-list bound fails before any convergence
- **WHEN** collected paths exceed 200000 entries or 64 MiB accumulated path bytes
- **THEN** the operation fails with `E_IO` (`context.reason: paths_overflow`) before applying any per-path convergence, and `doctor`/`sync status` expose the actionable condition

#### Scenario: Timeout kills the process tree
- **WHEN** a git operation exceeds `sync.opTimeoutSeconds`
- **THEN** the operation fails with an actionable error (`E_IO`, `context.reason=timeout`), the direct child and its descendants are terminated, and no partial commit keeps the sync window open

#### Scenario: Oversized diagnostic output is truncated, not misparsed
- **WHEN** git writes more than 1 MiB of diagnostic output to stdout or stderr
- **THEN** the diagnostic output is truncated at the cap, the remaining bytes are drained so the child cannot block, and the result is reported with the truncation rather than parsed as a complete record

### Requirement: Local commit and sync scheduling
After a committed write to a tracked path, the daemon SHALL debounce `sync.quietSeconds` and then create a local commit with the fixed message `sync: local changes`; a commit SHALL NOT be created when there is nothing to commit, and the quiet commit MUST NOT push. When `sync.auto=true`, a periodic task SHALL run at `sync.intervalMinutes` and execute "collect pending commits → fetch → pull --rebase --autostash → push" as one non-overlapping operation. Only one sync operation SHALL run at a time; a scheduled run that finds a manual pull/push in progress SHALL skip rather than queue. On startup with `sync.pullOnStart=true`, one asynchronous pull SHALL be attempted without delaying `ready`.

#### Scenario: Quiet commit batches writes and does not push
- **WHEN** several tracked writes occur within one `sync.quietSeconds` window
- **THEN** exactly one `sync: local changes` commit is created after the window, the remote is not contacted, and no commit is created when the tree was already clean

#### Scenario: Startup pull does not delay readiness
- **WHEN** the daemon starts with `sync.pullOnStart=true` and a slow remote
- **THEN** `/health.ready` becomes true without waiting for the pull and the pull result is observable through `sync status`/logs

#### Scenario: Overlapping runs are skipped
- **WHEN** a scheduled interval fires while a manual `sync pull` is still running
- **THEN** the scheduled run is skipped, no second git process is started, and the next interval or write can trigger again

### Requirement: SSH host trust
`sync trust-host --yes` SHALL display the remote host's key fingerprint (taken from the configured remote) and only then write or replace the entry in `.grain/known_hosts`. Without `--yes` the command SHALL display the fingerprint and MUST NOT modify `.grain/known_hosts`. `--force` SHALL be required to replace an existing entry. SSH subprocesses SHALL trust only hosts present in `.grain/known_hosts` with strict checking enabled; an unknown or changed host key SHALL fail the operation with an actionable error and MUST NOT be auto-accepted.

#### Scenario: Trust requires explicit confirmation
- **WHEN** `grain sync trust-host` runs without `--yes`
- **THEN** the fingerprint is printed, `.grain/known_hosts` is unchanged, and the command exits 2 with `E_INVALID` indicating confirmation is required

#### Scenario: Unknown host key blocks the pull
- **WHEN** a pull targets a host whose key is absent from `.grain/known_hosts`
- **THEN** the pull fails with an actionable `E_IO` message naming `grain sync trust-host`, no data is pulled, and strict host checking is not disabled

### Requirement: Pull window and crash convergence
Before a pull changes the work tree, the daemon SHALL persist `syncWindow` in `sync-state.json` with `startedAt`, `preHead`, the total affected-path count and a bounded sample of affected paths (the sample is for status/diagnostics only; it MUST NOT be used as the convergence set), and while the window exists it SHALL pause drift classification. On success it SHALL recompute the authority from the workspace bytes (`written_by=sync`), update the Tantivy document and the `notes_scan` row for each affected path, and only then clear the window. On startup (or before the next write) an unfinished window SHALL be converged by recomputing the full affected set from `preHead..HEAD` through the streamed path-list channel, then by path: an existing path SHALL be re-registered from its bytes; a missing path SHALL have its authority row, Tantivy document and `notes_scan` row removed and MUST NOT be restored or written to the trash; a rename SHALL be handled once as "old path missing" and once as "new path existing". If `syncWindow.preHead` equals the current `HEAD`, the window SHALL be cleared without data changes. If the affected set cannot be recomputed (git unavailable) or convergence fails for any reason (I/O, integrity, path-list bound), the window SHALL remain with a stuck marker, `doctor` SHALL report `sync.window_stuck`, and business writes SHALL return `E_BUSY` until it is resolved. If the pull changed `secrets/.vault/**`, the in-memory vault session SHALL be invalidated and the metadata re-read read-only; corrupt metadata SHALL surface `E_IO` on vault operations without blocking notes/index reads. Convergence SHALL be idempotent across repeated crashes.

#### Scenario: Pull updates are not treated as drift
- **WHEN** a pull rewrites or deletes tracked files while the sync window is persisted
- **THEN** the watcher does not create drift evidence or restore the previous bytes, and the authority/index/scan state matches the pulled workspace

#### Scenario: Crash before pull takes effect
- **WHEN** the daemon is killed after writing the window but before the pull changed `HEAD`
- **THEN** the next recovery sees `preHead == HEAD`, clears the window, and changes no authority/index/scan row

#### Scenario: Crash after pull takes effect
- **WHEN** the daemon is killed after the pull changed `HEAD` and files but before the window was cleared
- **THEN** recovery recomputes the affected set from `preHead..HEAD`, re-registers existing paths from their bytes, removes missing paths from authority/index/scan without restoring or trashing them, and clears the window exactly once

#### Scenario: Recovery converges a large affected set
- **WHEN** a pull changed 50,000 tracked paths and the persisted window only stored a bounded sample
- **THEN** recovery recomputes the complete affected set from `preHead..HEAD` and converges every path, not just the sample

#### Scenario: Stuck window blocks writes for any convergence failure
- **WHEN** the window cannot be converged because the git repository is unavailable, a path-list bound is exceeded, or an I/O/integrity failure occurs
- **THEN** business writes return `E_BUSY`, `doctor` reports `sync.window_stuck` with an actionable repair, and `sync status` shows the pending window (`pathCount` + bounded sample) without leaking the remote URL

#### Scenario: Pull changes vault metadata
- **WHEN** a pull rewrites files under `secrets/.vault/`
- **THEN** the active vault session is invalidated, metadata is re-read read-only, and notes/index operations continue while vault operations follow the documented `E_AUTH`/`E_IO` behavior

### Requirement: Conflict handling without destructive recovery
On a rebase conflict the system SHALL run `rebase --abort` (or the documented equivalent safe abort) and return `E_CONFLICT` with the affected paths. It MUST NOT run `push --force`, `reset --hard`, or auto-choose a side, and MUST NOT delete local commits or uncommitted writes. After a conflict the working tree and authority SHALL remain consistent with the pre-operation state.

#### Scenario: Non-fast-forward pull conflict
- **WHEN** a pull encounters a rebase conflict
- **THEN** `rebase --abort` restores the previous state, the command returns `E_CONFLICT` with the conflicting paths, and no local file or commit is force-overwritten

#### Scenario: Push is rejected as non-fast-forward
- **WHEN** a push is rejected because the remote advanced
- **THEN** the command returns `E_CONFLICT` with guidance to pull first, and no forced push is attempted

### Requirement: Sync status and doctor
`sync status` SHALL be read-only and MUST NOT contact the network. It SHALL report the backend, repository state (configured, remote set, branch/head, dirty/pending commits), effective settings, scheduler state, the persisted window (`pathCount` plus a bounded sample of paths when present), the last run result and git availability, in the documented JSON shape, without leaking credential-bearing remote URLs. `sync doctor` SHALL be read-only, report stable issue codes for not-configured backend, missing remote, unavailable git, an existing unconverged window (`sync.window_stuck`, regardless of the convergence failure cause), missing `known_hosts` for an SSH remote and legacy line-ending risk, and SHALL exit 3 when it reports findings and 0 when clean.

#### Scenario: Status works offline
- **WHEN** the remote is unreachable and `grain sync status --json` runs
- **THEN** the command returns the local state (including the last known result) without contacting the network or failing

#### Scenario: Doctor reports an actionable finding
- **WHEN** the git executable is missing while the backend is `git`
- **THEN** `sync doctor` reports the stable finding, exits 3, and does not mutate repository or data state

#### Scenario: Doctor reports an unconverged window for any cause
- **WHEN** a persisted window cannot be converged because of a path-list bound or an I/O failure while git itself is readable
- **THEN** `sync doctor` reports `sync.window_stuck`, exits 3, and `sync status` shows `pending.stuck=true` with `pathCount` and a bounded sample

### Requirement: Cross-platform subprocess and byte behavior
On Windows the git subprocess SHALL be created suspended, assigned to a Job Object with kill-on-close, and then resumed, or the timeout path SHALL enumerate and kill the job/descendants; `\\?\`-prefixed paths MUST NOT be passed as git arguments, and paths given to `GIT_SSH_COMMAND`/`UserKnownHostsFile` SHALL use forward slashes or quoting that survives the shell-free invocation. On Linux the git process SHALL start in its own process group and be killed with the group signal. On both platforms the tracked files SHALL keep LF bytes after a pull/commit round trip. Verification runs on Windows 11 x64 and on Linux x64 with an ext4 data directory; `/mnt/*` is not a supported data-directory location.

#### Scenario: LF survives a round trip
- **WHEN** a note with LF bytes is committed, pushed, pulled into a second data directory on the same platform, and read back
- **THEN** its bytes are unchanged, `.gitattributes` and the `-c` overrides prevent CRLF conversion, and no drift is reported

#### Scenario: Windows long path is passed to git without the verbatim prefix
- **WHEN** a tracked file path would require a `\\?\` prefix for Rust file APIs on Windows
- **THEN** the path given to git is normalized/quotable without the verbatim prefix and the operation succeeds
