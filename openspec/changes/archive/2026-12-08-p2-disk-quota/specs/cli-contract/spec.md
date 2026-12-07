# Spec Delta

## ADDED Requirements

### Requirement: Disk usage output includes quota
`grain disk usage --json` SHALL print the documented `disk usage` object including the additive `quota` object (`trash`/`drift`/`storage`/`backup`) with the existing fields unchanged. The human-readable output SHALL show effective limits and mark over-limit categories with the remediation command. The command SHALL exit 0 whether or not an over-limit condition exists, and MUST NOT create user data or mutate state.

#### Scenario: JSON includes quota and keeps old fields
- **WHEN** `grain disk usage --json` succeeds
- **THEN** stdout contains exactly one JSON object with the previous byte-count fields plus `quota`, and the exit code is 0

#### Scenario: Over-limit is reported without failure
- **WHEN** the trash exceeds `trash.maxBytes`
- **THEN** the command still exits 0 and both JSON (`quota.trash.over=true`) and human output report the over-limit condition

### Requirement: Doctor storage-risk findings
`doctor check` SHALL report `drift_over_limit` and `free_space_low` in addition to the existing `trash_over_limit`, without modifying data, and SHALL exit 3 when any finding is present. Findings SHALL carry measured values and limits, and `--fix-acl` SHALL NOT change this read-only behavior.

#### Scenario: Doctor exits 3 for storage risk
- **WHEN** drift evidence exceeds `drift.maxBytes` or free space is below `storage.minFreeBytes`
- **THEN** `doctor check` prints the finding and exits 3 without writing files

#### Scenario: Disabled limits produce no finding
- **WHEN** the relevant limit is 0 or the usage is within it
- **THEN** no storage-risk finding is reported and the exit code follows the other findings only
