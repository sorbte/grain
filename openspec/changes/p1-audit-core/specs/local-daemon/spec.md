# Spec Delta

## ADDED Requirements

### Requirement: Audit repair before readiness

Before publishing `ready`, startup SHALL open the secret audit log and repair an incomplete trailing line (truncate only the partial tail, fsync, record an `audit.repair` event); complete lines MUST NOT be dropped and the repair MUST be idempotent. When repair would be unsafe, startup MUST NOT truncate or delete data, MUST keep audit fail-closed, and MUST let `doctor` report the actionable repair instead of claiming health.

#### Scenario: Audit repair happens before ready

- **WHEN** startup finds an incomplete trailing audit line
- **THEN** it truncates only the partial tail, records an `audit.repair` event, and only then publishes `ready` with the chain intact

#### Scenario: Unsafe audit repair is not silently accepted

- **WHEN** startup discovers audit damage that cannot be safely repaired
- **THEN** it does not truncate or delete data, keeps audit fail-closed so plaintext reads fail, and `doctor` reports an actionable repair instead of claiming the audit log is healthy
