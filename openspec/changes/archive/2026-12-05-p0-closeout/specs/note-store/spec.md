# Spec Delta

## ADDED Requirements

### Requirement: Linux directory fsync failure is observable
On Linux, after a rename publishes authoritative bytes, the system SHALL fsync the parent directory; if that fsync fails the operation SHALL return `E_IO` with a stable `context.reason` documented in `docs/architecture.md` §5.11 and MUST NOT report success. On Windows, where no documented directory fsync API exists, the best-effort behavior and the power-loss window SHALL be documented and never reported as durable.

#### Scenario: Linux parent-directory fsync fails
- **WHEN** the parent-directory fsync fails after the atomic rename (fault injected in a test)
- **THEN** the write returns `E_IO` with the documented reason, does not report success, and recovery converges the file/authority state without exposing a half-written note

#### Scenario: Windows power-loss window is not overstated
- **WHEN** a content write succeeds on Windows
- **THEN** the system does not claim directory-fsync durability, and health/doctor/documentation reference the documented Windows power-loss window
