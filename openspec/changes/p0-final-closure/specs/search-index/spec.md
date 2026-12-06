# Spec Delta

## ADDED Requirements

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
