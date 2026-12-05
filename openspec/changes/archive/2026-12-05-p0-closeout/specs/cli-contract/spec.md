# Spec Delta

## ADDED Requirements

### Requirement: ACL repair replaces explicit broad ACEs
`doctor check --fix-acl` SHALL repair sensitive data-directory ACLs by replacing explicit broad ACEs (for example Everyone/Users allow) with a DACL restricted to the current user plus permitted system/administrator read ACEs, and report the repaired paths. If the repair cannot be applied it SHALL report a finding and exit 3 rather than claim success. Default `doctor check` SHALL remain read-only.

#### Scenario: Explicit broad ACE is repaired
- **WHEN** a sensitive data-directory path has an explicit broad ACE (for example Everyone/Users allow) and the operator runs `doctor check --fix-acl`
- **THEN** the repaired paths are listed, a subsequent permission verification passes, and findings that remain still produce exit 3

#### Scenario: Inherited broad ACL is repaired
- **WHEN** a sensitive directory inherits a broad ACE from its parent
- **THEN** the repaired DACL no longer grants access to users other than the current user/SYSTEM/Administrators, and the repair is reported

#### Scenario: ACL repair cannot be applied
- **WHEN** the repair cannot replace the DACL (permission denied or unsupported filesystem)
- **THEN** doctor reports the failure with an actionable message and exits 3; it does not claim the ACL was fixed

#### Scenario: Default doctor invocation is read-only
- **WHEN** `doctor check` runs without `--fix-acl`
- **THEN** no DACL or file is modified, regardless of findings

### Requirement: Linux permission errors are actionable
On Linux, CLI commands that cannot read or write the data directory or a sensitive runtime path SHALL exit with the documented `E_IO` exit code, print an actionable message, and MUST NOT panic or create the user skeleton. Read-only commands MUST avoid creating user data.

#### Scenario: Unwritable data directory
- **WHEN** a CLI command targets a data directory the current user cannot write
- **THEN** it exits with the documented `E_IO` exit code, prints an actionable message, does not panic, and creates no notes/secrets skeleton

#### Scenario: Unwritable sensitive runtime path
- **WHEN** a command needs a sensitive runtime path (for example token or lock) that cannot be read or written
- **THEN** it fails with an actionable `E_IO` and does not silently continue with widened permissions
