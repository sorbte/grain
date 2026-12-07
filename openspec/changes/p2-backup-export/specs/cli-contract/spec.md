# Spec Delta

## ADDED Requirements

### Requirement: Backup export command
The CLI SHALL provide `grain backup export --out <zip|dir> [--part-max-bytes <n>] [--yes]` as a long-running command with no global request timeout. It SHALL NOT accept `--json` (exit 2 as an unknown option). On success it SHALL report the output path, file counts, total bytes and part count in human-readable form. It SHALL exit 0 on success, 2 for `E_INVALID` (including `context.reason: size_limit`) and 3 for `E_CONFLICT`/`E_IO`/`E_BUSY`. An existing target without `--yes` SHALL exit 3 with `E_CONFLICT` and MUST NOT modify the target.

#### Scenario: Successful export output
- **WHEN** `grain backup export --out /tmp/backup.zip` succeeds
- **THEN** the command exits 0 and prints the output path, note/secret counts and byte size without printing any plaintext or file bodies

#### Scenario: Write command rejects JSON mode
- **WHEN** `grain backup export --out out.zip --json` is invoked
- **THEN** the CLI exits 2 with the unknown-option usage error and writes no package

#### Scenario: Existing target without confirmation
- **WHEN** `--out` already exists and `--yes` is omitted
- **THEN** the command exits 3 with `E_CONFLICT`, the existing file stays byte-identical, and no temporary file remains

#### Scenario: Size limit failure
- **WHEN** the planned package exceeds the configured limits and `--out` is a file
- **THEN** the command exits 2 with `E_INVALID` and `context.reason: size_limit`, and writes nothing
