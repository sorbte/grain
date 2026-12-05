# Spec Delta

## ADDED Requirements

### Requirement: Startup budget measurement
The 50k warm-start budget SHALL be measured inside the daemon process from the start of daemon initialization to `/health.ready`, identically on Windows and Linux. The expected threshold is §9.1's 300 ms until calibration records an actual threshold; parent-process/CLI startup time MAY be recorded as auxiliary and MUST NOT be compared with the internal budget.

#### Scenario: Internal startup measurement
- **WHEN** a 50k warm-start measurement is produced on either platform
- **THEN** the evidence reports the daemon-internal `start`→`/health.ready` duration, platform, binary identity and sampling method, and the §9.1 comparison uses that duration

#### Scenario: CLI-observed time is auxiliary
- **WHEN** `daemon start` is timed from the CLI parent process
- **THEN** the result is recorded as auxiliary and is not used to claim the internal startup budget passed or failed
