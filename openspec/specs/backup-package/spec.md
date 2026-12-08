# backup-package Specification

## Purpose

Defines the backup package Grain produces: contents and exclusions, manifests and the authority projection, single versus split packages, deterministic archive bytes, snapshot pinning, safe output handling, limits and the export error surface.

## Requirements

### Requirement: Package contents and exclusions
A backup package SHALL contain exactly the current content files (`notes/**`, `secrets/**`, including `secrets/.vault/**`) and the two metadata files (`authority.json`, plus `manifest.json` for a single package or `backup.json` for a split package). It MUST NOT contain other `.grain/` content (index, audit, logs, settings, shares, sync state), trash rows, object bytes, temporary files or symbolic links. Exporting SHALL NOT require unlocking the vault and MUST NOT decrypt or re-encrypt any secret; `secrets/.vault/**` SHALL be copied as ciphertext with a verified sha256.

#### Scenario: Package contains content files and metadata only
- **WHEN** a data directory with notes, secrets, a vault and audit/index state is exported
- **THEN** the package contains `notes/**`, `secrets/**` (including `secrets/.vault/**`), `authority.json` and the manifest, and no other `.grain/` file, trash row or object byte

#### Scenario: Export works while the vault is locked
- **WHEN** the vault is locked and the operator runs `backup export`
- **THEN** the package is produced without an unlock prompt and the vault payloads remain ciphertext

#### Scenario: Symbolic links are never followed
- **WHEN** a path under the content scope is a symbolic link or escapes the data directory
- **THEN** it is not included as a followed target; the export excludes it and reports it in `skipped` rather than embedding outside bytes

### Requirement: Metadata manifests
A single package SHALL include `manifest.json` v1 with `{kind:"backup",v:1,backupId,createdAt,counts:{notes,secrets},files:[{path,sha256,bytes}]}`; a split package SHALL include `backup.json` v1 with the full `files[]`, `parts:[{name,bytes,sha256}]` sorted by name. `files` SHALL be sorted by `path` code point and MUST list only content files (never the manifest or `authority.json` itself); `counts` SHALL match the listed files. `authority.json` SHALL be `{v:1,records:[{path,domain,sha256,size,written_by,written_at}]}` containing only the current `files` records and no object bytes; in split packages it SHALL appear only in the first part. Each manifest SHALL be at most 8 MiB.

#### Scenario: Manifest counts and ordering
- **WHEN** the content set has more than one note and one secret
- **THEN** `files[]` is sorted by path code point, `counts` equals the number of note/secret files, and the manifest lists no metadata file itself

#### Scenario: Authority records exclude trash and objects
- **WHEN** the data directory has trashed entries and content objects
- **THEN** `authority.json` contains only current `files` rows and no trashed record or object byte

#### Scenario: Manifest size limit
- **WHEN** the generated manifest would exceed 8 MiB
- **THEN** the export fails with `E_INVALID` (`context.reason: size_limit`), writes no final package, and leaves no partial output behind

### Requirement: Single package versus split package
The export SHALL compute the planned total bytes from the snapshot before writing. When `--out` ends with `.zip` and the total is within `backup.partMaxBytes`, it SHALL write one zip containing `manifest.json`. When `--out` is a directory, or the total exceeds `partMaxBytes`, it SHALL write a split directory: `backup.json` plus `part-0001.zip`, `part-0002.zip`, … where each part is at most `partMaxBytes`, contains only files, and part names are zero-padded and sorted. If the total exceeds the threshold and `--out` is a file path, the command SHALL fail with `E_INVALID` (`context.reason: size_limit`) and perform zero writes.

#### Scenario: Small export is a single package
- **WHEN** a small data directory is exported to `backup.zip` with the default part limit
- **THEN** one zip containing `manifest.json` and all content files is produced and no `backup.json` exists

#### Scenario: Split threshold produces parts
- **WHEN** `--part-max-bytes` is set small enough that the content does not fit one part
- **THEN** a directory with `backup.json` and `part-0001.zip`… is produced, each part respects the limit, and `authority.json` appears only in the first part

#### Scenario: Oversized target file is rejected before writing
- **WHEN** the planned total exceeds the part limit and `--out` is a `.zip` path
- **THEN** the command returns `E_INVALID` with `context.reason: size_limit`, writes nothing, and the target path is unchanged

### Requirement: Deterministic archive bytes
For the same content and metadata, export SHALL produce byte-identical output on repeated runs on the same platform: entries sorted by path code point, mtime fixed to `createdAt`, file permissions fixed to `0644` (directories `0755`), no platform-specific extra fields, forward-slash entry names, and a fixed compression level. Export SHALL be reproducible across Windows and Linux for the same content (cross-platform equality is a target verified only when both platform runs are recorded).

#### Scenario: Repeated export with identical metadata is byte-identical
- **WHEN** the same unchanged content and the same metadata (`backupId`/`createdAt`) are exported twice to different output paths
- **THEN** the two packages have identical sha256 and identical entry metadata

> Normal exports take a fresh `backupId`/`createdAt` per run, so two ordinary exports are intentionally different packages; byte-identical output is required for identical content **and** metadata (as verified by the determinism spike), not for two independent runs.

#### Scenario: Entry metadata is platform independent
- **WHEN** the package is inspected
- **THEN** every entry name uses `/`, every file mtime equals `createdAt`, every file mode is `0644`, and no host-specific extra field is present

### Requirement: Consistent snapshot and export pinning
Export SHALL take the file-list snapshot and compute metadata under the write lock for only the time needed to snapshot (milliseconds), release the lock, and then stream object bytes by their snapshot sha256. Changes to the source after the snapshot MUST NOT change the package. While an export is in flight, objects and `secrets/.vault/**` files referenced by the snapshot MUST NOT be deleted by cleanup/GC; the implementation SHALL register a snapshot pin and release it on success or failure. If a referenced byte cannot be read or its sha256 does not match, the export SHALL fail with `E_IO` (integrity) and remove partial output rather than emit a package with wrong bytes.

#### Scenario: Concurrent writes do not leak into the snapshot
- **WHEN** a note is updated after the export snapshot but before the stream finishes
- **THEN** the package contains the pre-snapshot bytes recorded in `files[]`, and the package's sha256 values match that snapshot

#### Scenario: Snapshot-referenced bytes are pinned
- **WHEN** a purge/cleanup runs while an export still streams a snapshot
- **THEN** the referenced objects and vault files are not removed, the export completes, and the pin is released afterwards

#### Scenario: Corrupt object bytes fail the export
- **WHEN** a referenced object's bytes no longer match its recorded sha256
- **THEN** the export fails with `E_IO`, removes the partial package, and does not silently emit different bytes

### Requirement: Output safety and overwrite confirmation
Export SHALL write to a temporary path in the output directory, fsync the file (and on Linux fsync the parent directory after rename), then atomically rename to the final path. Existing targets SHALL require `--yes`; without it the command SHALL return `E_CONFLICT` and leave the target unchanged. With `--yes`, after a successful export the command SHALL delete only old `part-*.zip` files from the previous `backup.json` that are no longer referenced, and MUST NOT delete other files in the directory. On disk-full or I/O failure the command SHALL remove the partial output and return `E_IO` (`context.reason: disk_full` for space exhaustion). Output files SHALL be readable only by the current user.

#### Scenario: Existing target requires confirmation
- **WHEN** `backup export --out existing.zip` runs without `--yes`
- **THEN** it returns `E_CONFLICT`, the existing file is unchanged, and no temporary file remains

#### Scenario: Stale parts are cleaned only when confirmed
- **WHEN** the same split directory is re-exported with `--yes` and the new content needs fewer parts
- **THEN** only the old `part-*.zip` files not referenced by the new `backup.json` are removed, and unrelated files in the directory stay

#### Scenario: Disk-full leaves no half package
- **WHEN** the write fails because the volume is full
- **THEN** the command returns `E_IO` with `context.reason: disk_full`, removes the temporary/partial output, and does not report success

### Requirement: Limits and Zip64
The export SHALL enforce: single file ≤64 MiB, each part ≤`backup.partMaxBytes`, total bytes ≤`backup.maxBytes`, file count ≤20000, parts ≤`backup.maxParts`, manifests ≤8 MiB. Any violation SHALL return `E_INVALID` with `context.reason: size_limit` before writing, or remove partial output if detected mid-write. When `backup.partMaxBytes` is configured above the Zip64 threshold, the writer SHALL explicitly enable Zip64 rather than fail or truncate; readers are expected to support Zip64 regardless.

#### Scenario: File count limit
- **WHEN** the snapshot contains more than 20000 content files
- **THEN** the export fails with `E_INVALID` (`size_limit`) and writes nothing

#### Scenario: Zip64 is enabled for large parts
- **WHEN** the configured part limit exceeds the Zip64 threshold
- **THEN** the writer enables Zip64 explicitly and the produced part remains readable by a Zip64-capable reader

### Requirement: Export error surface
Export failures SHALL use the stable codes: `E_INVALID` for invalid options/limits/size, `E_CONFLICT` for an existing target without `--yes`, `E_IO` for integrity, disk-full, fsync and other I/O failures, `E_BUSY` only when the data directory is in a maintenance state that forbids the snapshot. The command SHALL NOT report success for a partial or unverified package, and SHALL NOT expose credentials, plaintext or absolute host paths in errors.

#### Scenario: Invalid part size
- **WHEN** `--part-max-bytes` is outside the configured range or smaller than a single file
- **THEN** the command exits 2 with `E_INVALID` before writing any output

#### Scenario: Busy data directory
- **WHEN** the snapshot cannot be taken because a maintenance operation holds the writer
- **THEN** the command returns `E_BUSY` and produces no output file
