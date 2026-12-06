# Spec Delta

## ADDED Requirements

### Requirement: Actual large-body budget is REP-bound and review-gated

When the provisional large-body budget is still exceeded after tested optimizations, the system SHALL require an explicit calibration review before recording an actual threshold. The review MUST bind the threshold to a declared Reference Environment Profile (REP) and be reflected in the architecture and acceptance report; the 8 MiB limit, control-character rules, error codes and transport limits MUST remain unchanged.

#### Scenario: Calibration review closes an over-budget result

- **WHEN** two independent, behavior-preserving optimizations have been measured and the legal 8 MiB worst-token write still exceeds the provisional peak/settled budget
- **THEN** an explicit calibration review records the raw samples, the optimization evidence, the root-cause/profile evidence and the REP, demonstrates no regression in the other §9.1 metrics, and either records an actual threshold or leaves the result as not passing

#### Scenario: No threshold change without review

- **WHEN** a large-body measurement exceeds the provisional budget and no calibration review has been completed
- **THEN** the result remains reported as not passing and no expected or actual threshold is silently changed

#### Scenario: Within-budget result keeps the expected threshold

- **WHEN** the final measured worst-token peak and settled values are within the provisional budget on a declared REP
- **THEN** the result is reported as passing against the expected threshold and no calibration is required

#### Scenario: Idle steady-state is not used as a substitute

- **WHEN** the large-body write budget or its calibration is reported
- **THEN** write-path peak and settled values are reported separately from the §9.1 idle steady-state RSS budget
