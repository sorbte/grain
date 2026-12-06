# search-index Specification

## Purpose

Defines the observable contract for the Tantivy-backed search index: design schema, generation/rebuild, incremental consistency, query semantics, fallback completeness, list pagination, and the design-schema benchmark.

## Requirements

### Requirement: Index generation and rebuild
The index SHALL be a rebuildable cache with generation directories and an atomic current pointer, using the design schema in `docs/architecture.md` §5.6. A rebuild MUST verify document count and MUST keep the previous generation usable on failure.
#### Scenario: Initial build
- **WHEN** no usable index generation exists and the daemon starts
- **THEN** it builds a generation from authoritative notes and only then reports `indexReady=true`

#### Scenario: Failed rebuild
- **WHEN** a rebuild fails partway
- **THEN** the previous generation remains readable and the health state reports a rebuild failure; no partial generation becomes current

### Requirement: Incremental index consistency
Every content write, rename and delete MUST update the index document and the scan sidecar before the intent is cleared, or leave a recoverable pending state. The system MUST NOT leave stale or duplicate documents for a path after a successful operation. If index maintenance fails after file/authority commit, the operation MUST remain successful with `indexStale=true`, and recovery/doctor MUST be able to repair the affected path.

#### Scenario: Write updates search
- **WHEN** a note is created, updated, renamed or deleted and the operation succeeds
- **THEN** a subsequent search reflects the new title/body/path and no longer returns the old path as a current note

#### Scenario: Recover missing index entry
- **WHEN** an intent proves the file/authority commit but the index entry is missing
- **THEN** recovery restores the Tantivy document and scan-sidecar row for the path and clears the intent

### Requirement: Query construction and filters
Queries SHALL be built only from normalized tokens and MUST NOT pass user input to a query parser. CJK SHALL use overlapping bigrams with phrase semantics, and a single bigram MUST use a term query. ASCII identifiers SHALL support whole-token, camelCase and separator forms; `project` SHALL be exact and `tags` any-match; limits SHALL reject with `E_INVALID`.
#### Scenario: Two-character CJK query
- **WHEN** a client searches for a two-character CJK term such as `连接`
- **THEN** the query is executed as a single-term query, returns matching notes without panicking, and becomes a phrase only when the normalized query has at least two tokens

#### Scenario: Identifier query
- **WHEN** a client searches for `kb_store` or `HTTP/2`
- **THEN** the separator-split terms are matched in order via a phrase query and do not require an impossible whole-token field value

### Requirement: Honest result completeness and fallback
Zero-hit responses MUST NOT claim the knowledge is absent unless the index is not stale and fallback completed. `E_NOT_FOUND` SHALL carry `no_results`, `index_stale`, `fallback_skipped` or `fallback_truncated`, and results SHALL report `indexStale`, `substringScan` and main-path-only `totalHits`.
#### Scenario: Truly absent knowledge
- **WHEN** a query returns no hits, the index is not stale, and the fallback completed over the permitted scope
- **THEN** the result is `E_NOT_FOUND` with `reason=no_results` and the fixed "知识库没有" wording

#### Scenario: Stale or disabled fallback
- **WHEN** the index is stale, the fallback was skipped by scale/configuration, or the fallback budget was truncated
- **THEN** the result uses the corresponding reason and says retrieval may be incomplete; it MUST NOT claim the knowledge is absent

### Requirement: List pagination and filters
`notes list` and `kb_list` MUST return notes sorted by path ascending with `limit` default 100/max 1000, `offset` default 0, `total`, and `indexStale`. Filters MUST be `project` exact and `tags` any-match. When the index is unavailable, the system MUST fall back to authoritative object metadata page-by-page and still return a correct page and `indexStale=true`; when the index is corrupt, list/search MUST return `E_IO` rather than partial results presented as complete.

#### Scenario: Pagination
- **WHEN** a client requests page 2 of 100 with offset 100
- **THEN** the response contains the next 100 paths in path order and the total count

#### Scenario: Index unavailable fallback
- **WHEN** the index cannot be used for a list request
- **THEN** the page is served from authoritative objects and is marked `indexStale=true`

### Requirement: Design-schema benchmark
The system SHALL provide `grain bench` with a deterministic synthetic corpus and temporary data directory, measuring at least 2k/10k/50k document builds, index bytes, query p50/p95, segment count and process RSS. The benchmark MUST use the §5.6 design schema and MUST state its measurement conditions; budget comparisons MUST follow §9.1's pre-declared targets and calibration policy. Prototype-schema results (for example 0.358×) MUST NOT be accepted as the design-schema result.

#### Scenario: Baseline run
- **WHEN** `grain bench --docs 50000` is executed
- **THEN** it produces a JSON/markdown report with build, index, query, segment and RSS metrics and exits successfully

#### Scenario: Budget comparison
- **WHEN** a benchmark result exceeds a §9.1 target
- **THEN** the result is reported against the measured baseline and the calibration policy; it is not silently relabeled as passing

### Requirement: Real-corpus and daemon-process benchmark measurements
`grain bench` SHALL support an operator-supplied real corpus in read-only mode and SHALL provide measurements of the real daemon process: 50k steady-state RSS, CLI hot median, startup-to-`/health.ready`, and index commit p95. Reports MUST record corpus provenance/size, the measured process boundary, the platform, and either 3-run medians or raw samples; daemon budget comparisons MUST use §9.1 targets and MUST NOT substitute the bench process RSS for the daemon.

#### Scenario: Real corpus read-only run
- **WHEN** an operator runs `grain bench --corpus <dir>` against a readable corpus
- **THEN** the report includes corpus document count/bytes and build/query/index metrics, the corpus is not copied or modified, and no note content or absolute corpus path is logged
- **AND** a missing, unreadable or non-directory corpus path returns `E_INVALID` before any benchmark work starts

#### Scenario: Daemon process measurement
- **WHEN** a 50k daemon steady-state RSS / CLI hot / startup-ready measurement is produced
- **THEN** the evidence names the daemon process (not the bench harness), the platform and the sampling method, and reports 3-run medians or all raw samples
- **AND** if measured daemon RSS exceeds the §9.1 target it is reported as not passing with the measured value and the calibration-policy note; it is never relabeled as passing

#### Scenario: Bench process RSS is not a daemon budget
- **WHEN** a report contains only `grain bench` process `rssMb`
- **THEN** that number is not compared against the daemon steady-state RSS target and the report states the process boundary explicitly

### Requirement: Public non-synthetic corpus provenance
`grain bench --corpus` SHALL also accept public articles/documents collected by the tooling, not only operator-supplied private corpora; the report MUST record the corpus source kind, a source/license note, document count and bytes without note content or absolute paths. A public corpus MUST NOT be described as the user's private corpus or as representative of all users.

#### Scenario: Public corpus run
- **WHEN** a benchmark runs against a public corpus collected from articles/documents
- **THEN** the report includes `sourceKind=public`, a source/license note, document count/bytes and the measured metrics, and no note content or absolute corpus path

#### Scenario: Public corpus is not user data
- **WHEN** a public-corpus report is presented
- **THEN** it does not claim to be the user's private corpus or a representative sample of all users, and the same §9.1 budget/calibration wording applies

### Requirement: Final-tree benchmark evidence

The final P0 release tree SHALL be measured with the design schema at 2k/10k/50k document sizes and with a strict cold rebuild protocol: a cold process, an independent temporary data directory, and at least three runs per platform reported as a median with raw samples. The evidence MUST identify the process boundary, platform/REP, corpus kind and binary identity, and MUST NOT substitute a prototype-schema or warm-process number for the design-schema result.

#### Scenario: Strict cold rebuild is measured

- **WHEN** the final release binary rebuilds a prepared 50k corpus in a cold process with an independent temporary data directory
- **THEN** the report records wall time and process RSS for at least three runs per platform and compares the median with the §9.1 rebuild target

#### Scenario: All three document sizes are measured

- **WHEN** the final-tree benchmark evidence is produced
- **THEN** 2k, 10k and 50k builds are each measured with the design schema, and any missing size is reported as not measured rather than extrapolated as passing

#### Scenario: Process boundary is explicit

- **WHEN** a rebuild, query or RSS number is reported
- **THEN** the evidence states whether it came from a cold `grain bench` process, a daemon process or a client round-trip, and does not compare a bench-process RSS with the daemon steady-state budget

### Requirement: Daemon-internal index commit latency

The daemon SHALL expose index commit latency as structured timing evidence produced inside the daemon process, and the benchmark report SHALL derive commit p95 from that evidence. A client round-trip or MCP request duration MUST NOT be reported as the index commit p95.

#### Scenario: Commit latency is measured inside the daemon

- **WHEN** the final-tree daemon benchmark writes a batch of notes through the real MCP endpoint
- **THEN** the evidence contains daemon-internal commit timing samples and reports a p95 with the sample count and platform

#### Scenario: Client round-trip is not accepted as commit p95

- **WHEN** a report only has a client-side or MCP round-trip duration
- **THEN** it is labeled as a round-trip proxy and is not substituted for the index commit p95
