# Spec Delta

## ADDED Requirements

### Requirement: Backup import command
The CLI SHALL provide `grain backup import (--from <zip|dir> | --resume <restoreId>) [--mode merge|replace] [--on-conflict ours|theirs|keep-both] [--curate] [--offline] [--yes]` as a long-running command with no global request timeout. It SHALL NOT accept `--json` (exit 2). It SHALL print the `restoreId`, mode, counts and, for curated imports, the `curationPath` and whether it is `awaiting: "curation"`. Exit codes SHALL be 0 on success, 2 for `E_INVALID` (including `--mode replace` without `--yes`), and 3 for `E_CONFLICT`/`E_IO`/`E_BUSY`/`E_LOCKED`/`E_NOT_FOUND`/`E_UNSUPPORTED`. `--resume` without `--from` SHALL use the restore site, and `--from` SHALL be optional when the site already contains the package.

#### Scenario: Import reports the restore result
- **WHEN** `grain backup import --from backup.zip --mode merge` succeeds
- **THEN** the command exits 0 and prints the `restoreId`, mode, note/secret counts and any skipped count without printing note bodies or secret values

#### Scenario: Curated first phase reports the path
- **WHEN** `grain backup import --from backup.zip --curate` succeeds
- **THEN** the command exits 0 and prints `restoreId`, `curationPath` and `awaiting: curation`, and writes no note/secret

#### Scenario: Replace without confirmation
- **WHEN** `--mode replace` is passed without `--yes`
- **THEN** the command exits 2 with an actionable `E_INVALID` and changes no data

#### Scenario: Resume of a missing site
- **WHEN** `grain backup import --resume <unknown>` runs
- **THEN** the command exits 3 with `E_NOT_FOUND` and lists the known restore sites or guidance

#### Scenario: Write command rejects JSON mode
- **WHEN** `grain backup import --from backup.zip --json` is invoked
- **THEN** the CLI exits 2 with the unknown-option usage error and starts no import
