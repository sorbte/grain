# Spec Delta

## ADDED Requirements

### Requirement: Zero-hit completeness fields reflect actual scan state
Zero-hit `kb_search` responses SHALL carry the actual `indexStale` state and the actual fallback outcome in `structuredContent.substringScan` (`skipped`/`scanned`/`truncated`). These fields MUST NOT be inferred solely from the `reason` value; when the index is stale but the fallback actually scanned, the response SHALL report `substringScan=scanned` with `indexStale=true`.

#### Scenario: Stale index with completed fallback scan
- **WHEN** the index is stale or pending but the substring fallback scans the permitted scope and finds no hit
- **THEN** the result is `E_NOT_FOUND` with `reason=index_stale`, `structuredContent.indexStale=true` and `substringScan=scanned`

#### Scenario: Fallback skipped
- **WHEN** the query triggers no fallback because it is disabled or over the auto scale limit
- **THEN** `structuredContent.substringScan=skipped` and the response does not claim the knowledge is absent
