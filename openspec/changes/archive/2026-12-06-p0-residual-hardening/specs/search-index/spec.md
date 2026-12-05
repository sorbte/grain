# Spec Delta

## ADDED Requirements

### Requirement: Public non-synthetic corpus provenance
`grain bench --corpus` SHALL also accept public articles/documents collected by the tooling, not only operator-supplied private corpora; the report MUST record the corpus source kind, a source/license note, document count and bytes without note content or absolute paths. A public corpus MUST NOT be described as the user's private corpus or as representative of all users.

#### Scenario: Public corpus run
- **WHEN** a benchmark runs against a public corpus collected from articles/documents
- **THEN** the report includes `sourceKind=public`, a source/license note, document count/bytes and the measured metrics, and no note content or absolute corpus path

#### Scenario: Public corpus is not user data
- **WHEN** a public-corpus report is presented
- **THEN** it does not claim to be the user's private corpus or a representative sample of all users, and the same §9.1 budget/calibration wording applies
