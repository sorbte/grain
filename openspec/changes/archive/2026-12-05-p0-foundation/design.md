# Design

## Context

Grain currently has a reviewed design (`docs/architecture.md` v2.1), P0 preflight results (`docs/preflight-report.md`) and no product code. P0 must deliver the first runnable foundation on Windows 11 x64 and Linux x64: a single binary with CLI + daemon, Markdown note store, Tantivy search, watch/drift handling, crash recovery, MCP, and a P0 CLI. The specs in `openspec/changes/p0-foundation/specs/` define the observable contract; this design records the implementation approach and the decisions that are not already fixed by the architecture.

Preflight already established: design-schema Tantivy indexing and query mechanics work (50k: 0.4234×, 3.575 s build, slowest p95 1.348 ms); rmcp 3.12.1 HTTP+stdio works for 2026-07-28 stateless; Windows/Linux platform probes and cross-builds work. Still unverified: daemon steady-state RSS, `notes_scan` sidecar size, Windows same-condition bench, real corpus, MCP SSE/pagination/body limits, and strict rejection of the rmcp legacy header path.

## Goals / Non-Goals

**Goals:**

- Ship a P0 Rust workspace and single `grain` binary implementing the P0 capability set, with both Windows and Linux paths from the first commit.
- Make the write path crash-safe and honest: one writer, intent-based convergence, no silent index success, recoverable trash/drift.
- Keep the architecture contract stable: no changes to `docs/architecture.md` contracts are expected; any necessary change is made in the architecture doc before code/tests.
- Produce measured evidence for §9.1 budgets and the P0 acceptance list (1–6, 10–15, 18–21, 24, 26, 27).
- Reuse `preflight/` as the regression harness base rather than creating a parallel test stack.

**Non-Goals:**

- No vault/secrets, audit, agent credentials, or `secret_*`/`staging_*`/`kb_status` MCP tools (P1/P3).
- No sync, backup, share, release packaging, installer, GUI, macOS, cloud, vector search, MCP SSE or legacy protocol compatibility.
- No new architectural contracts beyond what `docs/architecture.md` v2.1 already defines.
- No production data migration (greenfield data directory); no promise of power-loss zero-loss or same-user malicious-process defense.

## Decisions

### D1. Workspace layout and dependency direction

Create a Cargo workspace at the repository root with `crates/grain` (binary), `grain-core`, `grain-server`, `grain-cli`, `grain-bench`, mirroring `docs/architecture.md` §4.2. Keep `grain-core` free of server dependencies; put platform-specific OS calls in `grain-core::platform` behind small traits. Alternative: one crate in `src/` — rejected because server/CLI/bench ownership and Windows/Linux isolation become harder to test and review.

### D2. Runtime and the single-writer boundary

Use Tokio for HTTP/IPC/listening tasks but keep SQLite writes and Tantivy index operations on a dedicated writer thread (or a bounded blocking worker) fed by an mpsc queue. The async side sends commands and awaits oneshot replies; it never performs long SQLite/Tantivy work on a runtime worker. A write lock plus maintenance gate serializes all mutating work. Alternative: `spawn_blocking` for each write — rejected because long rebuilds/merges can occupy the blocking pool and make HTTP/IPC latency unpredictable; the architecture explicitly requires one writer.

### D3. Authority and file transactions

Use SQLite WAL (`synchronous=NORMAL`, one writer connection) for `files`/`trash`/`intents`; store raw note bytes in content-addressed objects. The intent state and the authority change are committed in the same database transaction; filesystem writes/deletes happen between states and are converged by sha256 on recovery. Use temp-file + fsync + rename for note writes, and fsync the parent directory on Linux. On Windows, treat directory persistence as best effort, use bounded retries for sharing violations, and expose the power-loss window rather than pretending it is closed. Alternative: write files first and update authority later without intents — rejected (listener/recovery cannot distinguish legitimate writes from external edits).

### D4. Recovery as the only convergence mechanism

Implement one `recovery` state machine, invoked at startup and for controlled repair; no ad-hoc recovery in CLI/MCP paths. It processes in the architecture's fixed order: index generation, intents, sync window (no-op in P0), backup/share/merge extension points (skipped), index pending/repair, object sampling. Every intent-kind/state action is idempotent and hash-based; failures are logged with stable reasons and surface as degraded/actionable states, never as success. Alternative: per-feature recovery — rejected because it duplicates logic and risks double-applying intents.

### D5. Index generations, one commit per write, and sidecar

Use generation directories plus an atomic `current` pointer; rebuild builds a new generation and switches only after document-count verification. Incremental writes delete by path, add the new document, update the scan sidecar, and commit once before clearing the intent; index failure after file/authority commit marks `indexStale`. Keep `body` non-stored and read snippets from authoritative objects. Maintenance merges segments only when above `index.maxSegments`. Alternative: in-place index update or storing note bodies in SQLite — rejected by ADR-12/ADR-13.

### D6. Query construction and completeness

Preprocess tokens in the application layer (NFKC, CJK bigrams, identifier splitting), write space-joined tokens to Tantivy's whitespace fields, and build Term/Phrase queries directly; never use QueryParser. Enforce a minimum of two terms before constructing a PhraseQuery (two-character CJK and split-to-one-token cases use a term query). Use field boosts 5/4/1, project exact and tags any-match. Fallback scans only `notes_scan`, and the response carries `indexStale`, `substringScan` and main-path-only `totalHits`; zero-hit messaging follows the reason rather than a single fixed sentence. Alternative: QueryParser or phrase-only CJK — rejected by §5.6.1/§6.4 and the 2-char panic finding.

### D7. Watch and drift handling

Treat OS watch events as hints, with a startup fast scan and periodic reconciliation. Classify changes against the authority hash; write evidence under `.grain/drift/<ts>/` then atomically restore authoritative bytes; leave unregistered files unindexed and report them; never adopt external changes silently. Restore retries on Windows sharing violations and leaves an intent/degraded state on failure. Alternative: rely on watch events alone — rejected by the platform spikes (Windows open-handle conflicts, Linux event edge cases).

### D8. Daemon, IPC, HTTP and MCP

Acquire an OS-level exclusive lock on `.grain/daemon.lock` (Windows share-mode lock; Linux flock) and treat a named mutex/port only as a hint. Expose local IPC (AF_UNIX with peer identity; Windows AF_UNIX with documented loopback+Bearer fallback) and a loopback-only HTTP server (`/health`, `/mcp`). MCP uses `rmcp` 3.12.1, Streamable HTTP with `legacy_session_mode=false`, JSON response, no event store/session, explicit 2026-07-28 version narrowing, and a stdio proxy that mirrors the same tools and exits on stdin EOF. P0 exposes only the eight `kb_*` tools; secret/staging/status tools are added by later milestones. Add an application-layer version gate if needed to reject the rmcp legacy header+no-metadata path instead of presenting it as a 2026-07-28 session. Alternative: stateful MCP sessions — rejected by ADR-16 and the preflight results.

### D9. CLI as an IPC client

Implement the P0 CLI with clap, delegating read/write/management operations to the daemon over IPC; only documented control commands (status/logs/set-port/bench/skill) may run locally. Keep one error/exit-code mapping table shared by CLI/IPC/MCP; write human-readable output to stdout and diagnostics to stderr. `--json` only on documented read-only commands (bench exception). Alternative: direct library calls from CLI — rejected because it would create a second writer/lock path.

### D10. Platform abstraction and operations

Put Windows-specific behavior (DACL, long paths, `ReplaceFileW`, Job Objects, AF_UNIX residual socket) behind a platform module; Linux behavior (0700/0600, flock, `SO_PEERCRED`, inotify, parent-directory fsync) likewise. Detect unsupported data-directory filesystems (notably `/mnt/*` drvfs) and report actionable errors instead of pretending permissions/events work. Use `doctor --fix-acl` for explicit Windows repair. Alternative: conditional code scattered across modules — rejected for reviewability and dual-platform testing.

### D11. Verification and evidence

Reuse `preflight/bench` for design-schema baselines, `preflight/mcp-e2e` for rmcp behavior, and `preflight/platform` for platform probes. Add crash-injection tests for every intent state and trash/drift path; add dual-platform e2e for the P0 acceptance items; run `cargo fmt/clippy/test` plus the P0 acceptance suite in CI. The benchmark and MCP probe are baselines, not product-level substitutes: P0 must also test the real daemon path and record both results. Alternative: rely on preflight evidence only — rejected because it does not exercise the product binary.

## Risks / Trade-offs

- [Windows has no documented directory fsync; power loss may lose recent renames] → fsync parent dirs on Linux, best-effort on Windows, keep recovery/health honest, document the residual window (R21).
- [SQLite `synchronous=NORMAL` may lose the last transactions on host power loss] → don't silently repair; rebuild authority from files via the documented disaster path (R14/R22), and test stale WAL + rename.
- [Index commit latency/read-your-writes is unverified (R5)] → single commit per write, measure commit p95 in P0; batch only if evidence requires it and record the contract change.
- [Windows open-handle rename conflicts] → bounded retries, reader `FILE_SHARE_DELETE`, single-writer model, and crash tests with external handles (R6).
- [rmcp legacy fallback accepts old header without per-request metadata] → application-layer version gate/tests; never present that path as 2026-07-28 support (R7).
- [List metadata depends on the index; large-list performance is unverified] → page-by-path from the index, fall back to authoritative objects per page when unavailable, mark `indexStale`, and benchmark 50k lists (R18).
- [P0 benchmark RSS is not daemon steady-state] → measure real daemon RSS in P0; never report the preflight harness RSS as a budget pass (preflight report §3).
- [P0 tool subset is narrower than the full design] → keep tool registration table-driven so P1/P3 additions don't change transport code; document the P0 surface in `kb_man`.
- [Two platforms diverge in tests] → CI matrix includes Windows native, Linux gnu and musl; platform probes and `doctor` are part of P0 exit criteria.

## Migration Plan

Greenfield repository: no data migration. Land the workspace and P0 capabilities behind the normal feature branch flow; keep preflight directories/results untouched. Rollback before release is by reverting the change branch; after a user has created data, the documented recovery/authority-rebuild path is the only supported repair (not a schema downgrade). No production data is used during P0 development or tests.

## Open Questions

- Whether the index commit p95 requires batching for large writes; P0 will measure and, if needed, adjust the write path while updating the spec/architecture first.
- Whether a strict application-layer MCP version gate is required in P0 or can be deferred with the documented failure mode; preflight shows the rmcp fallback, so P0 will implement the gate if it can do so without changing the transport contract.
- Whether 50k list latency requires a dedicated index field/ordering optimization; P0 will measure before adding schema fields.
