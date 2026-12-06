# vault Specification

## Purpose

Defines the observable contract for Grain's password vault core: control-file formats and versions, KDF and password policy, initialization/unlock/lock/password-change/recovery-code/keyfile behavior, session lifetime and single-flight derivation, unlock throttling, lockPending fail-closed state, system-keyring probing and degradation, agent credential materials, AAD-bound entry encryption primitives, read-only vault metadata listing, and platform-specific permission requirements.

## Requirements

### Requirement: Vault status is read-only and truthful
Vault status SHALL be read-only: with no vault it MUST report `exists=false` and succeed; with a vault it MUST report `exists`, `locked`, `vaultId` and `session` (§7.7) and report system-keyring availability truthfully. It MUST NOT unlock, create `notes/`/`secrets/`/`secrets/.vault/`, modify `vault-state.json`, or report a usable vault when the metadata needed for the answer is corrupt; corrupt or unreadable metadata MUST fail with `E_IO`.

#### Scenario: Status with no vault
- **WHEN** `vault status` runs against a data directory that has no `secrets/.vault/meta.json`
- **THEN** it reports `exists=false`, unlocks nothing, returns exit code 0, and creates no user skeleton or vault file

#### Scenario: Status does not unlock
- **WHEN** `vault status` runs while the vault is locked and a valid password wrap exists
- **THEN** it reports `locked=true` with `session=null` and the vault remains locked

#### Scenario: Corrupt metadata is not reported as usable
- **WHEN** `secrets/.vault/meta.json` is truncated or fails JSON/version validation
- **THEN** `vault status` fails with `E_IO`, names the recovery action, and does not overwrite the file

### Requirement: Vault creation
`grain vault init --password-stdin [--keyfile <path>]` SHALL create the vault exactly once per data directory: generate a 32 B DEK, 128-bit `vaultId` and 32 B recovery code, write the wraps and `meta.json` last. An existing `meta.json` MUST fail with `E_CONFLICT` without overwriting; wraps without `meta.json` MUST be treated as not-created so a retry may overwrite them. The recovery code SHALL be displayed once and init MUST NOT start a session.

#### Scenario: Successful creation
- **WHEN** `vault init --password-stdin` runs against a data directory without a vault
- **THEN** `meta.json` and one password plus one recovery wrap exist, the recovery code is printed once, and `vault status` reports `exists=true, locked=true`

#### Scenario: Existing vault is never overwritten
- **WHEN** `vault init` runs and `secrets/.vault/meta.json` already exists
- **THEN** it fails with `E_CONFLICT`, leaves every existing wrap and `meta.json` byte-identical, and starts no session

#### Scenario: Residual wraps are not a created vault
- **WHEN** a previous init wrote wraps but crashed before writing `meta.json`, and init runs again
- **THEN** the vault is treated as not created, the retry may overwrite the residual wraps, and the result is a valid vault with exactly one `meta.json`

### Requirement: Recovery code and keyfile handling
A recovery code SHALL be 32 random bytes shown as 64 hexadecimal characters in 8 hyphenated groups; input MUST ignore hyphens, whitespace and case. A keyfile SHALL be exactly 48 bytes (32 B key plus 16 B salt): `init --keyfile` MUST generate it when absent and read it when present, while `unlock --keyfile` MUST only read it. Wrong length or unreadable keyfiles MUST fail with `E_INVALID`/`E_IO` and MUST NOT create a session.

#### Scenario: Recovery code normalization
- **WHEN** unlock is given the correct recovery code with uppercase letters, spaces and hyphens removed or rearranged
- **THEN** the recovery wrap succeeds and the same DEK is obtained as with the standard grouped display

#### Scenario: Keyfile generated once and reused
- **WHEN** `vault init --keyfile <file>` runs with a path that does not exist, and later `vault unlock --keyfile <file>` runs
- **THEN** init creates a 48-byte `0600`/restricted-ACL keyfile, unlock reads it successfully, and the file is unchanged by unlock

#### Scenario: Wrong keyfile length
- **WHEN** unlock is given a keyfile whose length is not 48 bytes
- **THEN** it fails with `E_INVALID` and no session is created

### Requirement: Crash-safe metadata write ordering
Control-file writes SHALL be atomic (same-directory temporary file, fsync, rename; Linux parent-directory fsync, Windows `ReplaceFileW`/`MoveFileExW`, §5.11) and `meta.json` MUST NOT be created before the wraps it references. Existing vault metadata MUST NOT be overwritten and corrupt committed files MUST be reported as `E_IO` without automatic repair; a Linux parent-directory fsync failure MUST return `E_IO` with `context.reason=dir_fsync_failed`.

#### Scenario: Interrupted init leaves no created vault
- **WHEN** the process is killed after writing some wraps but before `meta.json` is renamed into place
- **THEN** the next `vault status` reports `exists=false`, the next init may overwrite the residual wraps, and no half-created vault is reported as created

#### Scenario: Directory fsync failure is not success
- **WHEN** on Linux the parent-directory fsync fails after a vault control-file rename
- **THEN** the operation returns `E_IO` with `context.reason=dir_fsync_failed` and the command does not report success

### Requirement: Control-file formats and versions
`meta.json`, `wraps/<wrapId>.json`, machine-level agent materials and `.grain/vault-state.json` SHALL use the v1 field sets of §5.13/§5.11 (UTF-8, no BOM, LF), ignore unknown fields, and reject `v>1` with `E_UNSUPPORTED`. Missing required fields or wrong field types MUST return `E_INVALID`; an unparsable or truncated committed file MUST return `E_IO` and MUST NOT be overwritten. Wrap `id` MUST be 16 hexadecimal characters and `vaultId` 32 hexadecimal characters.

#### Scenario: Unknown fields are ignored
- **WHEN** a v1 `meta.json` or wrap contains an additional field the current code does not know
- **THEN** the file is read successfully and the unknown field is preserved if the vault rewrites that file

#### Scenario: Unsupported version
- **WHEN** `meta.json` or a wrap has `v` greater than 1
- **THEN** the operation fails with `E_UNSUPPORTED` and does not modify the file

#### Scenario: Type error versus corruption
- **WHEN** a wrap parses as JSON but `nonce` is not a base64 string, versus a wrap file that is truncated mid-JSON
- **THEN** the first case fails with `E_INVALID` and the second with `E_IO`

### Requirement: KDF parameters validated before derivation
Before any argon2id derivation the reader MUST validate the wrap `kdf` block: `m <= 1 GiB`, `t <= 64`, `p <= 64`, `m >= 8p`, salt exactly 16 bytes and output 32 bytes; out-of-range or wrong-type parameters MUST return `E_INVALID` without starting the derivation, so a replaced malicious wrap cannot trigger a memory/CPU denial of service. `raw` and `hkdf-sha256` variants MUST validate their own fields (16 B salt, `info="grain:v1:keyfile"` for keyfiles). Unparsable wraps are `E_IO`.

#### Scenario: Over-limit KDF is rejected without deriving
- **WHEN** a wrap records `m=4194304` or `p=128`
- **THEN** unlock fails with `E_INVALID` before any argon2 memory allocation begins, and the failure is fast and bounded

#### Scenario: Valid recorded parameters are honored
- **WHEN** a wrap records `m=65536,t=3,p=1` with a 16-byte salt
- **THEN** derivation uses the recorded parameters and succeeds with the correct credential

#### Scenario: Keyfile KDF fields are validated
- **WHEN** a keyfile wrap records an hkdf `info` other than `grain:v1:keyfile` or a non-16-byte salt
- **THEN** unlock fails with `E_INVALID` before deriving

### Requirement: Password policy
Passwords SHALL be at least 12 Unicode code points and MUST NOT be truncated; values matching the built-in case-insensitive common weak-password list MUST be rejected with `E_INVALID`; an estimated entropy below 60 bits SHOULD only produce a warning and MUST NOT block. The policy applies to `init` and `passwd`, and passwords MUST NEVER appear in argv, logs, errors or JSON output.

#### Scenario: Too-short password
- **WHEN** init or passwd receives a password shorter than 12 Unicode code points
- **THEN** it fails with `E_INVALID`, writes no wrap, and does not echo the password

#### Scenario: Common weak password
- **WHEN** init receives a password from the built-in common weak-password list (any case)
- **THEN** it fails with `E_INVALID` and zero vault files are created

#### Scenario: Low entropy warns only
- **WHEN** a 12-code-point password is not on the weak list but is estimated below 60 bits of entropy
- **THEN** the vault is created or changed successfully with a warning, and no `E_INVALID` is returned

#### Scenario: Twelve CJK code points are accepted
- **WHEN** a password of 12 CJK code points is supplied
- **THEN** the policy accepts it as long as it is not on the weak list

### Requirement: Unlock credential semantics
`vault unlock` SHALL accept exactly one of password / recovery code / keyfile per request and MUST try every wrap of the requested type until one succeeds, because an interrupted password change can leave two valid wraps of one type. A successful unlock MUST yield the single vault DEK. A missing vault MUST return `E_NOT_FOUND`; a wrong credential, GCM failure or no matching wrap MUST return `E_AUTH`; secret material MUST NOT appear in the error.

#### Scenario: Wrong credential
- **WHEN** unlock is given an incorrect password
- **THEN** it fails with `E_AUTH`, counts one failed attempt, and no session is created

#### Scenario: Two password wraps after interrupted passwd
- **WHEN** a passwd was interrupted so both the old and new password wraps exist
- **THEN** unlocking with either the old or the new password succeeds

#### Scenario: Missing vault
- **WHEN** unlock runs in a data directory without a vault
- **THEN** it fails with `E_NOT_FOUND` and creates no files

### Requirement: Session lifetime and no renewal
A successful unlock SHALL open an in-memory session from the unlock instant with TTL `vault.sessionTtlSeconds` (default 600 s, range 60–86400, appendix A); accesses MUST NOT extend it and after expiry the vault is locked again. `vault.persistSession=true` (default false, explicit opt-in) SHALL create a non-expiring session only when the keyring is available, and `vault status` MUST then show it is non-expiring. Without a keyring only a process-lifetime session MAY exist.

#### Scenario: TTL expiry
- **WHEN** a session was unlocked with TTL 60 s and 61 s elapse
- **THEN** the vault is locked, `vault status` reports `locked=true`, and operations needing the DEK fail with `E_AUTH`

#### Scenario: Access does not renew TTL
- **WHEN** vault status/list are called repeatedly during a session with TTL 60 s
- **THEN** the session still expires at unlock time plus 60 s

#### Scenario: Persistent session is explicit and visible
- **WHEN** `vault.persistSession=true` is set and the keyring is available, then unlock succeeds
- **THEN** `vault status` reports a non-expiring session (`persistent=true`) and no expiry time

### Requirement: KDF single-flight and memory behavior
At most one argon2id derivation MAY run at a time per data directory: init, unlock and passwd SHALL share one serialized queue so concurrent requests wait rather than derive in parallel, and derivation MUST NOT block the async runtime workers. The transient approximately 65 MiB RSS of an `m=64 MiB` derivation belongs to the session operation and MUST NOT be counted as daemon steady-state (§9.2/§9.3: steady-state sampling happens at least 2 s after the derivation).

#### Scenario: Concurrent unlocks serialize
- **WHEN** two unlock requests arrive at the same time while a derivation is running
- **THEN** exactly one derivation runs at a time, both requests are served from the same vault, and neither observes a partially initialized key state

#### Scenario: Unlock waits for passwd
- **WHEN** an unlock request arrives while a password change is deriving
- **THEN** the unlock waits in the same single-flight queue instead of running a second argon2 calculation

#### Scenario: Derivation peak is not steady-state RSS
- **WHEN** daemon memory budget is measured around an unlock
- **THEN** the transient derivation peak is reported separately and steady-state RSS is sampled at least 2 s after derivation completes

### Requirement: Unlock failure throttling
Unlock failures SHALL be counted in memory; after `vault.unlockMaxAttempts` (default 5, range 1–20) consecutive failures the vault MUST reject further unlock attempts with `E_AUTH` for `vault.unlockLockSeconds` (default 60 s, range 1–3600), even when the credential is correct. A success MUST clear the counter, the counter and lockout MUST NOT survive a daemon restart, and throttling MUST NOT reveal whether a credential was correct.

#### Scenario: Lockout after configured failures
- **WHEN** five consecutive wrong passwords are submitted with defaults
- **THEN** the sixth attempt fails with `E_AUTH` without deriving, and the lockout lasts 60 s

#### Scenario: Correct credential during lockout is rejected
- **WHEN** the correct password is submitted while the failure lockout is active
- **THEN** it still fails with `E_AUTH` until the lockout window ends

#### Scenario: Restart clears the counter
- **WHEN** a daemon is restarted after reaching the failure limit
- **THEN** the in-memory counter is zero and a subsequent correct unlock succeeds without waiting out the previous lockout

### Requirement: Lock and lockPending fail-closed semantics
`vault lock` SHALL be idempotent. It MUST first persist `vault-state.json` `{v:1,lockPending:true,updatedAt}`, then clear the in-memory DEK and delete the keyring entry, then set `lockPending=false`. If keyring deletion fails it MUST return `E_IO` and keep `lockPending=true`, and no later command may restore a session from the keyring until a successful manual unlock or deletion. Missing, unreadable or unrecognized `lockPending` state MUST be treated as `lockPending=true` (fail closed).

#### Scenario: Normal lock
- **WHEN** `vault lock` runs with an active session and an available keyring
- **THEN** the state file records `lockPending=true` first, the DEK is cleared, the keyring entry is deleted, and the final state is `lockPending=false` with `locked=true`

#### Scenario: Keyring deletion failure keeps lockPending
- **WHEN** deleting the keyring entry fails during lock
- **THEN** the command returns `E_IO` and `vault-state.json` keeps `lockPending=true`

#### Scenario: Startup with lockPending skips keyring restore
- **WHEN** the daemon starts and `vault-state.json` says `lockPending=true`
- **THEN** it skips any keyring restore, reports the vault locked, and a subsequent explicit unlock clears the pending state

#### Scenario: Unreadable state file fails closed
- **WHEN** `vault-state.json` is corrupt or unreadable
- **THEN** the daemon treats the vault as `lockPending=true` and does not restore a session from the keyring

### Requirement: Password change repackaging
`grain vault passwd --new-password-stdin` SHALL require an unlocked session and MUST fail with `E_AUTH` without writes when locked. It MUST derive a new salt and KEK and atomically write a new password wrap before deleting the old password wrap; entry ciphertext, `vaultId` and recovery/keyfile/agent wraps MUST remain unchanged. Failure MUST leave the old wrap usable, and interruption between the two steps MUST leave both the old and new passwords usable.

#### Scenario: Successful password change
- **WHEN** passwd runs with a valid new password in an unlocked session
- **THEN** the new password unlocks the vault, the old password no longer does after the old wrap is deleted, and every entry ciphertext and other wrap stays byte-identical

#### Scenario: Locked session
- **WHEN** passwd runs while the vault is locked
- **THEN** it fails with `E_AUTH` and writes nothing

#### Scenario: Interrupted change leaves both passwords usable
- **WHEN** the process is killed after the new password wrap is written but before the old wrap is deleted
- **THEN** both the old and the new password unlock the same vault

#### Scenario: Weak new password
- **WHEN** passwd receives a password that fails the policy
- **THEN** it fails with `E_INVALID`, writes no wrap, and the old password still works

### Requirement: Keyring probe and cache rules
System-keyring caching SHALL be best effort: the daemon MUST probe write-read-delete with a 2–3 s timeout and MUST cache `{v,vaultId,dek,unlockedAt,expiresAt}` only when the probe succeeds. A cached entry whose `vaultId` differs from the current vault MUST be discarded, and restoring a cached session MUST happen only lazily on first secrets access, never at startup, and MUST be skipped while `lockPending=true`. Plaintext-file and keyctl fallbacks are forbidden.

#### Scenario: Windows Credential Manager available
- **WHEN** the keyring probe succeeds on Windows and unlock succeeds
- **THEN** a cache entry is written, a later restore path returns a session for the same `vaultId`, and `vault status` reports the keyring as available

#### Scenario: Cached DEK for a replaced vault is discarded
- **WHEN** the keyring holds an unexpired cache entry whose `vaultId` differs from the current `meta.json`
- **THEN** the cached DEK is discarded and never used to decrypt entries of the current vault

#### Scenario: No eager restore at startup
- **WHEN** the daemon starts while the keyring holds a valid cache entry and `lockPending=false`
- **THEN** no session is created at startup, and `vault status` does not report an unlocked session until the first secrets access path restores it lazily

### Requirement: Keyring unavailability degrades truthfully
When the system keyring is unavailable (WSL/headless Linux, locked Secret Service, Windows Credential Manager failure) the session MUST be process-local only and no key material MUST be written elsewhere; `vault status` MUST report the keyring state truthfully. `vault.persistSession=true` MUST NOT be reported as an active persistent session when the keyring is unavailable.

#### Scenario: Linux or WSL without Secret Service
- **WHEN** no Secret Service/DBus is available and unlock succeeds
- **THEN** only a process-lifetime session exists, no key material is written anywhere, and `vault status` reports the keyring as unavailable

#### Scenario: Persistent session is not claimed without a keyring
- **WHEN** `vault.persistSession=true` is set but the keyring is unavailable, then unlock succeeds
- **THEN** `vault status` does not report a non-expiring persistent session and the session remains process-lifetime

### Requirement: Agent creation and listing
`vault agent create --label <slug>` SHALL require an unlocked session, generate a 32 B authorization code displayed exactly once, and write a material file in the machine-level state directory outside the data directory containing the v1 wrap fields plus `label` and `fingerprint=sha256(authorization code)`. Labels MUST be unique per data directory (`E_CONFLICT` on duplicates). `vault agent list` MUST work without unlock and expose only `label`, `fingerprint` and `createdAt`.

#### Scenario: Create and list
- **WHEN** an unlocked vault runs `agent create --label ci` and then `agent list`
- **THEN** the authorization code is printed once, the material is written outside the data directory, and list shows exactly `{label,fingerprint,createdAt}`

#### Scenario: Duplicate label
- **WHEN** `agent create --label ci` runs twice for the same data directory
- **THEN** the second call fails with `E_CONFLICT` and the existing material is unchanged

#### Scenario: Locked vault cannot create
- **WHEN** `agent create` runs while the vault is locked
- **THEN** it fails with `E_AUTH` and writes no material

#### Scenario: Material outside the data directory
- **WHEN** an agent is created on Windows or Linux
- **THEN** its material exists only under the machine-level state directory with restricted permissions and no copy appears anywhere under the data directory

### Requirement: Agent credential verification and throttling

The vault SHALL verify agent authorization codes on every request in constant time, without caching or creating an unlock session. Invalid, revoked or corrupt credentials SHALL return `E_AUTH`; failed attempts SHALL be throttled per label by `vault.agentMaxFailures`/`vault.agentLockSeconds` without affecting other labels or `kb_*`.

#### Scenario: Valid agent key
- **WHEN** a request presents a valid authorization code for a non-revoked agent
- **THEN** verification succeeds with that agent's label/fingerprint, no human unlock session is created, and no cache entry is stored

#### Scenario: Invalid or revoked agent key
- **WHEN** the authorization code is unknown, belongs to a revoked agent, or its material is missing/corrupt
- **THEN** verification returns `E_AUTH`, does not reveal whether a label exists, and does not affect the main vault

#### Scenario: Per-label failure limit
- **WHEN** one label reaches `vault.agentMaxFailures` failed attempts
- **THEN** that label is locked for `vault.agentLockSeconds`, other labels continue to verify normally, and `kb_*` operations are unaffected

### Requirement: Agent revocation and corruption tolerance
`vault agent revoke --label <slug>` SHALL make the agent authorization code invalid immediately and remove its material. Missing or corrupt agent materials MUST be treated as an invalid agent for that label without affecting the main vault, and materials MUST NOT enter the data directory, git, backups, shares, index or logs.

#### Scenario: Revoked key no longer validates
- **WHEN** `agent revoke --label ci` succeeds
- **THEN** the material is removed and validation of the previously issued authorization code fails

#### Scenario: Corrupt material is isolated
- **WHEN** an agent material file is truncated or fails version validation
- **THEN** that agent is treated as invalid, `agent list`/`revoke` do not affect other agents or the main vault, and no data-directory file is created

### Requirement: Entry encryption and AAD binding
Entry encryption SHALL use AES-256-GCM with a fresh 12 B nonce per write and a 16 B tag stored separately. AAD MUST be `main:v1:<vaultId>:<normalized relative path>` (`/`-separated, NFC, original case, no `./`), rejecting `.`/`..`/absolute paths and symlink escapes. A rename or move MUST decrypt and re-encrypt under the new AAD; copying ciphertext between paths is forbidden.

#### Scenario: Round trip under the bound AAD
- **WHEN** a payload is encrypted for `secrets/github.md` and decrypted with the same vault and path
- **THEN** the ordered fields are returned exactly

#### Scenario: AAD path mismatch fails
- **WHEN** a ciphertext written for `secrets/github.md` is decrypted with AAD for `secrets/gitlab.md`
- **THEN** decryption fails with `E_IO` and `context.reason=secret_integrity`, and no plaintext is returned

#### Scenario: Ciphertext cannot be copied to another path
- **WHEN** a ciphertext block is copied to a different entry path without re-encryption
- **THEN** reading it fails integrity validation and requires decrypt-then-re-encrypt under the new AAD

### Requirement: Entry payload validation
Entry payload v1 SHALL be UTF-8 JSON with ordered non-empty `fields`; keys MUST match `^[a-z][a-z0-9_-]{0,63}$`, be unique, each value `<= 8 KiB` and the whole payload `<= 16 KiB`. Violations MUST return `E_INVALID` and write no entry; a block or payload `v` greater than 1 MUST return `E_UNSUPPORTED` without returning plaintext.

#### Scenario: Payload limits
- **WHEN** a payload has duplicate field keys, an invalid key pattern, a value over 8 KiB or a total over 16 KiB
- **THEN** the operation fails with `E_INVALID` and writes no entry

#### Scenario: Unsupported payload or block version
- **WHEN** a block or payload declares `v` greater than 1
- **THEN** the operation fails with `E_UNSUPPORTED` and does not return plaintext

### Requirement: Entry metadata listing without unlock
`vault list` SHALL read only plaintext frontmatter metadata and MUST NOT require unlock. Each entry MUST expose only `path`, `title`, `created` and `updated`; encrypted fields MUST never appear. Pagination SHALL default to `limit=100` (maximum 1000) and `offset=0`, returning `entries`, `total`, `limit` and `offset`; an empty result is a normal success. The command MUST NOT create `secrets/` or `secrets/.vault/`, MUST NOT unlock, and MUST NOT take the write lock.

#### Scenario: Locked vault still lists metadata
- **WHEN** `vault list` runs while the vault is locked
- **THEN** it returns the plaintext metadata of existing entries without unlocking or changing any file

#### Scenario: Pagination contract
- **WHEN** more entries exist than the requested page size
- **THEN** `total`, `limit`, `offset` and the returned page follow the documented pagination rules

#### Scenario: No vault means empty success
- **WHEN** `vault list` runs against a data directory without a vault
- **THEN** it returns an empty page with `total=0` and succeeds without creating `secrets/`

### Requirement: Filesystem permissions and platform failure
Vault secrets/keyfile/agent paths SHALL be restricted to the current user on both platforms, re-verified after creation, and fail closed with `E_IO` when permissions are wider than required or DACL enforcement fails. A `/mnt/*` data directory SHALL be rejected with the existing P0 `E_INVALID` (`reason=unsupported_filesystem`). Agent materials SHALL live outside the data directory.

#### Scenario: Linux permissions verified
- **WHEN** a vault is created on Linux (ext4)
- **THEN** `secrets/.vault/`, `meta.json`, wraps and the keyfile have `0700`/`0600` and post-create verification passes

#### Scenario: Linux over-wide permissions fail closed
- **WHEN** a vault path has permissions wider than the required mode
- **THEN** the operation fails with `E_IO` and does not continue with widened permissions

#### Scenario: /mnt data directory follows the P0 rejection contract
- **WHEN** the data directory is under `/mnt/*` (drvfs)
- **THEN** the operation fails with `E_INVALID` and `context.reason=unsupported_filesystem`, and no vault file is created

#### Scenario: Windows ACL cannot be enforced
- **WHEN** the Windows DACL cannot be restricted to the current user on a vault path
- **THEN** the operation fails with `E_IO` with an actionable message and does not silently continue

#### Scenario: Agent directory is outside the data directory
- **WHEN** the machine-level agent directory cannot be created or verified outside the data directory
- **THEN** agent operations fail with `E_IO` and never fall back to storing materials inside the data directory

### Requirement: Vault write-lock serialization
Vault mutations (`init`, `passwd`, `agent create`, `agent revoke`) SHALL run under the daemon write lock and MUST NOT expose partial vault state; when a long operation holds the write lock they MUST fail with `E_BUSY`. Vault reads (`status`, `list`, `agent list`) MUST remain available while the write lock is held and MUST NOT acquire it.

#### Scenario: Vault write during a long maintenance write
- **WHEN** `vault init` or `vault passwd` arrives while another long write holds the daemon write lock
- **THEN** the vault mutation returns `E_BUSY` and no partial vault file is published

#### Scenario: Vault reads during a write
- **WHEN** `vault status` or `vault list` runs while the write lock is held
- **THEN** the read completes without waiting for the write lock and without changing vault state

### Requirement: Stable vault error codes
Vault failures SHALL use `E_AUTH` (wrong/absent credential, locked session, throttle), `E_IO` (integrity, corruption, permission, fsync), `E_CONFLICT` (vault exists, duplicate label), `E_INVALID` (weak password, bad KDF parameters, bad input) and `E_UNSUPPORTED` (format `v>1`). Reasons MUST appear only under `data.context.reason`; CLI exit code MUST be 2 for `E_INVALID` and 3 for the other codes, and messages MUST NOT echo credentials or plaintext.

#### Scenario: Stable error-code mapping
- **WHEN** vault operations fail for wrong credentials, corrupt files, existing vaults, weak passwords or future format versions
- **THEN** they return `E_AUTH`, `E_IO`, `E_CONFLICT`, `E_INVALID` and `E_UNSUPPORTED` respectively, and CLI exits 2 only for `E_INVALID`

### Requirement: No secret material leakage
Passwords, recovery codes, agent authorization codes, DEKs/KEKs and decrypted payloads MUST NOT appear in argv, logs, error messages, JSON output, indexes, backups, git repositories or share packages. The one-time recovery code and agent authorization code MAY be printed to stdout exactly once; after that no command may display them again. Logs MAY record only events, counts, error codes and timings.

#### Scenario: Init output does not echo the password
- **WHEN** `vault init --password-stdin` succeeds with `--json` absent
- **THEN** the recovery code is printed once and the password never appears in stdout, stderr or the daemon log

#### Scenario: Unlock errors do not leak credentials
- **WHEN** unlock fails with a wrong password or wrong recovery code
- **THEN** the error contains no credential, no key material and no plaintext, and the daemon log records only the event and error code

#### Scenario: Ciphertext storage excludes plaintext
- **WHEN** an entry is encrypted
- **THEN** the on-disk block and any log/index/backup artifact contain only ciphertext, nonce, tag, `vaultId` and the normalized path, never the decrypted payload
