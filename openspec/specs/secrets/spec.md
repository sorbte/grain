# secrets Specification

## Purpose

Defines the observable contract for encrypted secret entries: the `secrets/<slug>.md` shell and ciphertext block, AES-256-GCM/AAD binding, plaintext payload schema and limits, authoritative reads and integrity, listing without unlock, write/delete through the single-writer path, reference resolution, and fail-closed audit of plaintext on Windows and Linux.

## Requirements

### Requirement: Secret entry representation
Each secret entry SHALL be a Markdown file `secrets/<slug>.md` combining plaintext frontmatter (`title`, `created`, `updated`) with exactly one fenced `grain-secret` block carrying `v`, `vault`, `nonce` (12 bytes, base64), `data` (ciphertext, base64) and `tag` (16 bytes, base64). Only the frontmatter fields and the relative path may be plaintext; every field key and value SHALL exist only inside the encrypted payload.

#### Scenario: Entry file shape
- **WHEN** `secret_set` creates or replaces an entry
- **THEN** the file contains plaintext `title`/`created`/`updated` and exactly one `grain-secret` block with the five documented lines, and a scan of the file bytes does not contain any field value outside the block

#### Scenario: No plaintext outside the payload
- **WHEN** an entry is written with a sentinel field value
- **THEN** that sentinel appears nowhere in the entry file, log, index or audit record except inside the encrypted `data` line

### Requirement: Title uniqueness and path mapping
A title SHALL be unique within a data directory and MUST always map to one deterministic path, derived by the shared note slug function with NFC + casefold collision detection. `secret_set` on an existing title SHALL replace that entry; a different title that produces the same slug SHALL receive a `-2`…`-999` suffix; exhausting the suffixes SHALL return `E_CONFLICT`.

#### Scenario: Same title replaces the same file
- **WHEN** `secret_set` is called twice with the same title
- **THEN** exactly one entry file exists, the path is unchanged, and the content is the second payload

#### Scenario: Different title with the same slug
- **WHEN** two different titles normalize to the same slug in one data directory
- **THEN** the second entry receives a deterministic `-N` suffix on both Windows and Linux, and the suffixes are exhausted as `E_CONFLICT` rather than overwriting

### Requirement: Ciphertext and AAD binding
Entries SHALL be encrypted with AES-256-GCM under the vault data key with a fresh random 12-byte nonce per write, and AAD `main:v1:<vaultId>:<normalizedRelativePath>`; the 16-byte tag SHALL be stored separately in the block. Any path or vault change MUST decrypt and re-encrypt; ciphertext MUST NOT be copied across AADs. GCM/AAD verification failure SHALL return `E_IO` with `context.reason: secret_integrity` and MUST NOT return plaintext.

#### Scenario: AAD path mismatch
- **WHEN** ciphertext bound to one path is presented for decryption with another path or another vault id
- **THEN** decryption fails with `E_IO`/`secret_integrity` and no plaintext is returned

#### Scenario: Fresh nonce on replacement
- **WHEN** the same payload is written to the same entry twice
- **THEN** the stored nonce and ciphertext bytes differ between writes

### Requirement: Payload schema and limits
The decrypted payload SHALL be UTF-8 JSON `{"v":1,"fields":[{"key":"...","value":"..."}]}` with an ordered non-empty `fields` array; each `key` MUST match `^[a-z][a-z0-9_-]{0,63}$` and be unique; each value MUST be at most 8 KiB and the whole payload at most 16 KiB. Violations SHALL return `E_INVALID` with `context.field` before any write, and a payload `v` above 1 SHALL return `E_UNSUPPORTED`.

#### Scenario: Field over the size limit
- **WHEN** a field value exceeds 8 KiB or the serialized payload exceeds 16 KiB
- **THEN** the write returns `E_INVALID` with the offending field, and no file, authority row or trash record changes

#### Scenario: Invalid field key
- **WHEN** a field key is empty, not lower-case kebab/snake, longer than 64 characters, or duplicated
- **THEN** the write returns `E_INVALID` with `context.field` before touching data

#### Scenario: Unsupported payload version
- **WHEN** a payload declares `v` greater than 1
- **THEN** the read or write returns `E_UNSUPPORTED`

### Requirement: Version and corruption handling
On read, a secret block or payload whose `v` is greater than 1 SHALL return `E_UNSUPPORTED`; a malformed shell or block (missing required lines, invalid base64, wrong nonce or tag length) SHALL return `E_IO` with `context.reason: secret_integrity`; a missing title SHALL return `E_NOT_FOUND`. No error path may return partial plaintext or fall back to the on-disk file bytes.

#### Scenario: Corrupt ciphertext block
- **WHEN** a stored block is truncated or its nonce/tag has the wrong length
- **THEN** the read returns `E_IO`/`secret_integrity`, no plaintext is returned, and the entry is not silently skipped

#### Scenario: Unknown title
- **WHEN** a read targets a title that does not exist
- **THEN** the call returns `E_NOT_FOUND` without revealing other entries

### Requirement: Authoritative read source and integrity
`secret_get` and `secret_resolve` SHALL read the entry bytes from the authoritative object referenced by the `files` row for the entry path, verify the object SHA-256, and only then decrypt. If the object is missing or the hash differs, the call SHALL return `E_IO` with `context.reason: object_integrity` and MUST NOT return the current `secrets/*.md` file bytes.

#### Scenario: Corrupt or missing object
- **WHEN** the authoritative object is missing or its SHA-256 does not match the authority row
- **THEN** the read returns `E_IO`/`object_integrity`, returns no plaintext, and health/doctor reports degradation

#### Scenario: External file modification
- **WHEN** the `secrets/*.md` file is modified outside the daemon and a read happens before drift restoration
- **THEN** the read returns the authoritative object's entry, not the external bytes

### Requirement: Listing without unlock
`secret_list` SHALL return only `{path,title,created,updated}` read from the plaintext frontmatter stored in the authoritative object, ordered by path ascending, with `limit` default 100 and maximum 1000, `offset` default 0 and `total`; it MUST NOT require vault unlock, decrypt payloads, write read audit, or offer project/tags filters.

#### Scenario: List while locked
- **WHEN** `secret_list` is called while the vault is locked or not initialized
- **THEN** it returns the entry metadata without any field value and without an unlock prompt

#### Scenario: Pagination
- **WHEN** the secret set is larger than the requested page
- **THEN** `total`, `limit`, `offset` and the path-ordered page are consistent, and an offset past the end returns an empty array rather than an error

### Requirement: Credential gating for secret operations
`secret_get`, `secret_set`, `secret_delete` and `secret_resolve` SHALL require either an unlocked human session or a valid agent credential; with neither they SHALL return `E_AUTH`, MUST NOT modify data or return plaintext, and MUST NOT reveal whether a title exists. A missing vault SHALL also return `E_AUTH` with an actionable message to run `grain vault init`.

#### Scenario: Locked vault
- **WHEN** a secret read or write is attempted while the vault is locked
- **THEN** the call returns `E_AUTH`, the entry data is unchanged, and no plaintext is returned

#### Scenario: Valid agent credential without a session
- **WHEN** a valid agent credential decrypts and reads an entry
- **THEN** plaintext is returned with audit channel `mcp-agent-<label>` and no human unlock session is created

### Requirement: Overwrite and trash registration
`secret_set` SHALL encrypt the payload, write the object and the shell through the same single-writer intent path as notes, atomically replace the entry file, and register the previous entry version in the trash before an overwrite. Failures SHALL follow the documented intent states and MUST NOT report success for a partial write.

#### Scenario: Overwrite keeps the old version recoverable
- **WHEN** `secret_set` replaces an existing entry
- **THEN** the new payload is readable, and the previous entry version is registered in the trash and restorable by id while its path is unoccupied

#### Scenario: Crash before authority commit
- **WHEN** the process is killed after the entry file is written but before the authority commit
- **THEN** startup recovery either completes the forward commit or rolls the file back from the old object, and no partial entry is reported as success

### Requirement: Delete and restore
`secret_delete` SHALL require decryption capability, register the current entry in the trash, then delete the file and authority record; it MUST NOT write read audit. A deleted entry SHALL be restorable by trash id while its path is unoccupied, and restoration SHALL return `E_CONFLICT` when the path is occupied. Deleting without decryption capability SHALL return `E_AUTH` and leave data unchanged.

#### Scenario: Delete then restore
- **WHEN** an entry is deleted and later restored from the trash before its path is reused
- **THEN** the same encrypted entry and authority record are restored and readable; if the path was reused the restore returns `E_CONFLICT`

#### Scenario: Delete while locked
- **WHEN** `secret_delete` is called without an unlocked session or valid agent credential
- **THEN** it returns `E_AUTH` and the entry remains readable

### Requirement: Reference resolution
`secret_resolve` SHALL accept 1–50 refs, each a title or `title#field`, and resolve each independently with partial success: resolved items carry ordered fields; unresolved items carry a reason from `not_found`, `field_not_found`, `secret_integrity`, `vault_locked`. A malformed ref, a count outside 1–50, or an invalid field name SHALL return `E_INVALID` before any data access. Note references MUST NOT block note operations and MUST NOT create index entries.

#### Scenario: Partial success
- **WHEN** the refs mix existing titles, a missing title, a missing field and a corrupt entry
- **THEN** existing refs resolve with their fields, the others are returned as unresolved with the documented reasons, and the call does not fail as a whole

#### Scenario: Malformed refs
- **WHEN** the request carries zero refs, more than 50 refs, or a ref with an empty title/field
- **THEN** it returns `E_INVALID` before any entry is read or decrypted

### Requirement: Audit fail-closed before plaintext
Before returning any plaintext, the system MUST append an audit record with channel `cli`, `mcp` or `mcp-agent-<label>`, `op` `read` or `resolve`, and the entry's relative path; only after the append succeeds may plaintext be returned. If the append fails, the call SHALL return `E_IO` and MUST return no plaintext, including for a partially resolved `secret_resolve`. Audit records and logs MUST NOT contain field values.

#### Scenario: Audit cannot be written
- **WHEN** the audit append fails because the audit file is unwritable, corrupt or full
- **THEN** the secret read returns `E_IO` without any plaintext, and `secret_list` still works because it returns no plaintext

#### Scenario: Agent channel attribution
- **WHEN** a valid agent credential reads an entry
- **THEN** the audit record uses channel `mcp-agent-<label>` and contains the relative path but no field value

### Requirement: Plaintext output boundary
Field values SHALL be returned only by the documented read surfaces (`secret_get`, `secret_resolve`, `vault get`, CLI `secret get`) and MUST NOT appear in list responses, errors, logs, audit records, the search index, or backup/share manifests. CLI plaintext SHALL be written only to stdout with a terminal-recording warning on stderr; MCP text and `structuredContent` may carry plaintext only on those read calls.

#### Scenario: List and errors stay plaintext-free
- **WHEN** a caller lists entries or triggers `E_INVALID`/`E_AUTH`/`E_NOT_FOUND`/`E_IO` errors
- **THEN** the response, error text and logs contain no field value and no absolute path

#### Scenario: Plaintext not indexed or persisted
- **WHEN** an entry is written and the full-text search/index files, logs, audit and backups are inspected
- **THEN** no field value appears in any of them, and searching for a field value returns no hit

### Requirement: Cross-platform secret storage behavior
Both platforms SHALL use the same entry format, encryption and error contract. Secret files and `secrets/.vault/` SHALL be restricted to the current user (Linux directories `0700` and files `0600`, Windows DACL restricted to the current user), and atomic replacement, directory fsync and power-loss semantics SHALL follow the documented store rules. Linux verification data directories MUST be on ext4 and MUST NOT be under `/mnt/*`.

#### Scenario: Windows ACL
- **WHEN** an entry and the vault metadata are created on Windows
- **THEN** their DACL grants the current user (plus permitted system/administrator read ACEs) and not other users, and a failed ACL application returns `E_IO` instead of reporting success

#### Scenario: Linux permissions
- **WHEN** an entry is created on Linux under an ext4 data directory
- **THEN** the entry file is `0600` and its directories are `0700`, and a permission check failure surfaces as `E_IO` with an actionable message
