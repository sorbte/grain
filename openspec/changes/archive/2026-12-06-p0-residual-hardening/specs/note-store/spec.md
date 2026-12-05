# Spec Delta

## ADDED Requirements

### Requirement: Large-body write resource budget
The system SHALL bound and measure the peak memory used while accepting a legal maximum-size body (8 MiB) on both platforms. The measured peak RSS and post-write settled RSS SHALL be recorded against the §9.1 large-body budget, and an over-budget result MUST be reported as not passing with the measured value and calibration note rather than silently accepted. The 8 MiB size limit, control-character rules, error codes and transport limits are unchanged.

#### Scenario: Legal 8 MiB body is accepted with bounded peak memory
- **WHEN** `kb_store` accepts a legal 8 MiB body whose token density is representative of the documented worst case
- **THEN** the write succeeds, the measured write-path peak RSS is recorded, and the result is compared with the §9.1 large-body budget

#### Scenario: Large-body budget exceeded
- **WHEN** the measured peak RSS for the legal 8 MiB body exceeds the expected or actual large-body budget
- **THEN** the result is reported as not passing with raw samples, and either a tested optimization or an explicit calibration review is recorded; the 8 MiB contract is not reduced

#### Scenario: Idle steady-state budget is not conflated with write peak
- **WHEN** large-body write memory is reported
- **THEN** the report distinguishes write-path peak/settled values from the §9.1 idle steady-state RSS budget and does not substitute one for the other
