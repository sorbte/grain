# Spec Delta

## ADDED Requirements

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
