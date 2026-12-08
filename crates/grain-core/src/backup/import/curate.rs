//! Two-phase `--curate` / `--resume` import (`docs/architecture.md`
//! §5.10/§5.13/§6.8; design D7; OpenSpec change `p2-backup-restore`, tasks
//! 7.1–7.4).
//!
//! `--curate` splits a merge import into two independent phases so a human/AI can
//! review the package before any note or secret is written:
//!
//! 1. **Phase 1** ([`Engine::import_curate`]) — open + strictly verify the
//!    package (stage A), extract it into `.grain/backup-restore/<restoreId>/data/`
//!    (stage B), run every read-only package check a merge would run (notes,
//!    ciphertext shells, package vault structure + adoption rule), and write
//!    `curation-pending.json` (`{v,restoreId,packageSha256,manifestSha256?,
//!    sourceSetSha256,createdAt,fileCount,bytes}`). It returns `restoreId` and
//!    `curationPath` (`<site>/curation.json`), `awaiting:"curation"`, and
//!    deliberately **does not** take the write lock or touch `notes/`,
//!    `secrets/`, the authority database or the index: user data changes by
//!    zero bytes (asserted by the tests). No replace journal is written — a
//!    pending-curation site is a legitimate pending scene that startup recovery
//!    skips ([`crate::recovery`] step 4).
//! 2. **Between phases** — the daemon may run and the data may change; the
//!    pending site is preserved by startup recovery. `--resume <restoreId>`
//!    re-reads the site and judges conflicts against the **then-current** target
//!    state (there is deliberately no snapshot-consistency promise, §6.8).
//! 3. **Phase 2** ([`Engine::resume_curation`]) — locate the pending site, read
//!    `curation.json`, verify it (`v`, ordered `items`/`secrets`, every path
//!    belongs to the package content set, every decision is legal), verify the
//!    binding (`restoreId`/`packageSha256`/`sourceSetSha256` must equal the
//!    site's `curation-pending.json`), re-verify the extracted site bytes against
//!    `sourceSetSha256`/`fileCount`/`bytes`, and only then run the merge write
//!    path with curation semantics:
//!    - explicit `add` or any unlisted file → add-only: an occupied target path
//!      (same bytes or not) is skipped and counted, never a conflict;
//!    - explicit `skip` → not imported;
//!    - explicit `replace` → overwrite, previous bytes into the trash
//!      (`reason=overwrite`); identical bytes are a no-op, and a
//!      case/NFC-colliding secret (AAD-bound path) is refused like merge
//!      `theirs`.
//!
//! Binding mismatch → `E_CONFLICT` (`curation_binding`), missing site →
//! `E_NOT_FOUND` (`site_missing`), malformed curation → `E_INVALID`
//! (`curation_invalid`), corrupt site bytes → `E_IO` (`site_invalid`); all four
//! write nothing and keep the pending scene for correction. A successful resume
//! removes the site and `curation-pending.json`.
//!
//! `packageSha256` (`§5.13`): single package = SHA-256 of the raw
//! `manifest.json`; split package = SHA-256 over the raw `backup.json` SHA-256
//! followed by one `name\0sha256\0bytes\n` ASCII record per `parts[]` entry in
//! name-ascending order (see [`super::BackupPackage::package_sha256`]).
//! `sourceSetSha256` = content files in path order, each contributing
//! `path\0sha256\0bytes`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backup::BackupCounts;
use crate::engine::Engine;
use crate::error::{ErrorContext, GrainError, Result};
use crate::layout::{now_rfc3339, DataDir};
use crate::objects::sha256_file;
use crate::platform;
use crate::types::Domain;

use super::manifest::is_lower_hex;
use super::merge::{
    ensure_secret_vault_consistency, plan_curation, validate_package_notes, TargetIndex,
};
use super::vault::{plan_vault_adoption, validate_package_vault};
use super::{
    create_restore_site, remove_restore_site, restore_id_for, restore_site_dirs,
    validate_package_secret_shells, BackupPackage, ImportLimits, ImportMode, ImportResult,
    PackageFile, RestoreSite, CURATION_BINDING_REASON, CURATION_INVALID_REASON,
    CURATION_VERSION_REASON, RESTORE_ID_HEX_LEN, RESTORE_SITE_INVALID_REASON,
    RESTORE_SITE_IO_REASON, RESUME_SITE_MISSING_REASON,
};
/// `curation-pending.json` format version (`§5.13`).
pub const CURATION_PENDING_VERSION: u32 = 1;
/// `curation.json` format version for backup imports (`§5.13`).
pub const CURATION_VERSION: u32 = 1;
/// The handwritten curation plan file inside a pending restore site (`§5.13`).
pub const CURATION_FILE_NAME: &str = "curation.json";

/// Per-file curation decision (`§5.13` backup `curation.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CurationDecision {
    /// Add only: skip an occupied target path (never a conflict).
    Add,
    /// Overwrite an occupied target path (previous bytes into the trash).
    Replace,
    /// Do not import this file at all.
    Skip,
}

impl CurationDecision {
    /// Every legal decision, in documentation order.
    pub const ALL: [CurationDecision; 3] = [
        CurationDecision::Add,
        CurationDecision::Replace,
        CurationDecision::Skip,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            CurationDecision::Add => "add",
            CurationDecision::Replace => "replace",
            CurationDecision::Skip => "skip",
        }
    }
}

/// `<site>/curation-pending.json` v1 (`§5.13`): written by phase 1, the
/// binding source for [`Engine::resume_curation`]. Its presence marks the site
/// as a legitimate pending scene that startup recovery must not clean.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurationPending {
    pub v: u32,
    pub restore_id: String,
    /// `§5.13` definition: single package = SHA-256 of `manifest.json`; split =
    /// SHA-256 over `backup.json`'s SHA-256 + the ordered part records.
    pub package_sha256: String,
    /// SHA-256 of the raw manifest bytes (`manifest.json`/`backup.json`); kept
    /// for humans/tools, the binding uses `packageSha256`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    /// `path\0sha256\0bytes` over the content set in path order.
    pub source_set_sha256: String,
    pub created_at: String,
    /// Number of content files (`notes/**` + `secrets/**`, including
    /// `secrets/.vault/**`).
    pub file_count: u64,
    /// Total content bytes.
    pub bytes: u64,
}

impl CurationPending {
    pub fn new(
        restore_id: impl Into<String>,
        package_sha256: impl Into<String>,
        manifest_sha256: Option<String>,
        source_set_sha256: impl Into<String>,
        created_at: impl Into<String>,
        file_count: u64,
        bytes: u64,
    ) -> Self {
        Self {
            v: CURATION_PENDING_VERSION,
            restore_id: restore_id.into(),
            package_sha256: package_sha256.into(),
            manifest_sha256,
            source_set_sha256: source_set_sha256.into(),
            created_at: created_at.into(),
            file_count,
            bytes,
        }
    }

    /// Path of the pending marker inside a restore site.
    pub fn path_in(site_dir: &Path) -> PathBuf {
        site_dir.join(super::CURATION_PENDING_FILE_NAME)
    }

    /// Validate the v1 shape (`§5.13`); a corrupt pending file is an `E_IO`
    /// site-control error (it is restored state, not package input).
    pub fn validate(&self) -> Result<()> {
        if self.v > CURATION_PENDING_VERSION {
            return Err(GrainError::unsupported(format!(
                "curation-pending.json 版本 {} 高于当前支持的 v{CURATION_PENDING_VERSION}",
                self.v
            ))
            .with_reason(CURATION_VERSION_REASON));
        }
        if self.v != CURATION_PENDING_VERSION {
            return Err(site_invalid(format!(
                "curation-pending.json v 必须是 {CURATION_PENDING_VERSION}，实际 {}",
                self.v
            )));
        }
        if !is_lower_hex(&self.restore_id, RESTORE_ID_HEX_LEN) {
            return Err(site_invalid(format!(
                "curation-pending.json restoreId 必须是 {RESTORE_ID_HEX_LEN} 个十六进制字符（小写）"
            )));
        }
        if !is_lower_hex(&self.package_sha256, 64) {
            return Err(site_invalid(
                "curation-pending.json packageSha256 必须是 64 个十六进制字符（小写）",
            ));
        }
        if let Some(manifest_sha256) = &self.manifest_sha256 {
            if !is_lower_hex(manifest_sha256, 64) {
                return Err(site_invalid(
                    "curation-pending.json manifestSha256 必须是 64 个十六进制字符（小写）",
                ));
            }
        }
        if !is_lower_hex(&self.source_set_sha256, 64) {
            return Err(site_invalid(
                "curation-pending.json sourceSetSha256 必须是 64 个十六进制字符（小写）",
            ));
        }
        if self.created_at.trim().is_empty() {
            return Err(site_invalid("curation-pending.json createdAt 不能为空"));
        }
        Ok(())
    }
}

/// One `items[]` entry of the backup `curation.json` (`§5.13`).
///
/// Only `sourcePath` + `decision` change behavior in the backup v1 contract:
/// the note metadata fields exist for the shared share-curation schema and are
/// accepted (and ignored) so the same editor tooling can produce both files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurationItem {
    pub source_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keywords: Option<Vec<String>>,
    pub decision: CurationDecision,
}

/// One `secrets[]` entry of the backup `curation.json` (`§5.13`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurationSecretItem {
    pub source_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub decision: CurationDecision,
}

/// Handwritten `<site>/curation.json` v1 (`§5.13` backup variant): the share
/// schema with `restoreId`/`packageSha256` replacing `stagingId`/`version`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Curation {
    pub v: u32,
    pub restore_id: String,
    pub package_sha256: String,
    /// Optional mirror of the pending `manifestSha256`; when both sides carry it
    /// they must agree (the `packageSha256` binding is authoritative).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    pub source_set_sha256: String,
    /// Informational (who/when generated the plan); not part of the binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_at: Option<String>,
    pub items: Vec<CurationItem>,
    pub secrets: Vec<CurationSecretItem>,
}

impl Curation {
    /// Path of `curation.json` inside a restore site.
    pub fn path_in(site_dir: &Path) -> PathBuf {
        site_dir.join(CURATION_FILE_NAME)
    }

    /// Validate schema + sort order (`E_INVALID`/`E_UNSUPPORTED`).
    fn validate_shape(&self) -> Result<()> {
        if self.v > CURATION_VERSION {
            return Err(GrainError::unsupported(format!(
                "curation.json 版本 {} 高于当前支持的 v{CURATION_VERSION}；请升级 Grain 或重新生成",
                self.v
            ))
            .with_reason(CURATION_VERSION_REASON));
        }
        if self.v != CURATION_VERSION {
            return Err(curation_invalid(format!(
                "curation.json v 必须是 {CURATION_VERSION}，实际 {}",
                self.v
            )));
        }
        if !is_lower_hex(&self.restore_id, RESTORE_ID_HEX_LEN) {
            return Err(curation_invalid(
                "curation.json restoreId 必须是 32 个十六进制字符（小写）",
            ));
        }
        if !is_lower_hex(&self.package_sha256, 64) {
            return Err(curation_invalid(
                "curation.json packageSha256 必须是 64 个十六进制字符（小写）",
            ));
        }
        if let Some(manifest_sha256) = &self.manifest_sha256 {
            if !is_lower_hex(manifest_sha256, 64) {
                return Err(curation_invalid(
                    "curation.json manifestSha256 必须是 64 个十六进制字符（小写）",
                ));
            }
        }
        if !is_lower_hex(&self.source_set_sha256, 64) {
            return Err(curation_invalid(
                "curation.json sourceSetSha256 必须是 64 个十六进制字符（小写）",
            ));
        }
        Ok(())
    }

    /// Verify the binding against the site's `curation-pending.json`
    /// (`E_CONFLICT`/`curation_binding`).
    fn verify_binding(&self, pending: &CurationPending) -> Result<()> {
        let mut mismatched: Vec<&str> = Vec::new();
        if self.restore_id != pending.restore_id {
            mismatched.push("restoreId");
        }
        if self.package_sha256 != pending.package_sha256 {
            mismatched.push("packageSha256");
        }
        if self.source_set_sha256 != pending.source_set_sha256 {
            mismatched.push("sourceSetSha256");
        }
        if let (Some(curation), Some(pending)) = (
            self.manifest_sha256.as_ref(),
            pending.manifest_sha256.as_ref(),
        ) {
            if curation != pending {
                mismatched.push("manifestSha256");
            }
        }
        if mismatched.is_empty() {
            return Ok(());
        }
        Err(GrainError::conflict(format!(
            "curation.json 与 restore 现场的绑定不一致（{}）：备份包或现场可能在梳理期间被替换；\
             本次未导入任何内容，现场保留。请对同一现场重新生成 curation.json",
            mismatched.join("/")
        ))
        .with_context(ErrorContext {
            reason: Some(CURATION_BINDING_REASON.to_string()),
            ..Default::default()
        }))
    }

    /// Validate path membership/order/decisions against the package content set
    /// and resolve the decision map (`E_INVALID`/`curation_invalid`).
    fn resolve_decisions(
        &self,
        files: &[PackageFile],
    ) -> Result<HashMap<String, CurationDecision>> {
        let mut notes: Vec<&PackageFile> = files
            .iter()
            .filter(|file| file.domain == Some(Domain::Notes))
            .collect();
        let mut secrets: Vec<&PackageFile> = files
            .iter()
            .filter(|file| file.domain == Some(Domain::Secrets))
            .collect();
        notes.sort_by(|left, right| left.path.cmp(&right.path));
        secrets.sort_by(|left, right| left.path.cmp(&right.path));
        let note_paths: std::collections::HashSet<&str> =
            notes.iter().map(|file| file.path.as_str()).collect();
        let secret_paths: std::collections::HashSet<&str> =
            secrets.iter().map(|file| file.path.as_str()).collect();

        validate_sorted_paths(
            "items",
            self.items.iter().map(|item| item.source_path.as_str()),
        )?;
        validate_sorted_paths(
            "secrets",
            self.secrets.iter().map(|item| item.source_path.as_str()),
        )?;

        let mut decisions = HashMap::with_capacity(self.items.len() + self.secrets.len());
        for item in &self.items {
            if !note_paths.contains(item.source_path.as_str()) {
                return Err(curation_invalid(format!(
                    "curation.json items 中的路径不在备份包 notes/** 内容集合：{}",
                    item.source_path
                )));
            }
            insert_decision(&mut decisions, &item.source_path, item.decision)?;
        }
        for item in &self.secrets {
            if !secret_paths.contains(item.source_path.as_str()) {
                return Err(curation_invalid(format!(
                    "curation.json secrets 中的路径不在备份包 secrets/*.md 内容集合：{}",
                    item.source_path
                )));
            }
            insert_decision(&mut decisions, &item.source_path, item.decision)?;
        }
        Ok(decisions)
    }
}

/// `items`/`secrets` must be strictly path-ascending and unique (`§5.13`).
fn validate_sorted_paths<'a>(field: &str, paths: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut previous: Option<&str> = None;
    for path in paths {
        if let Some(previous) = previous {
            if previous >= path {
                return Err(curation_invalid(format!(
                    "curation.json {field} 必须按 sourcePath 严格升序且不重复（{} → {path}）",
                    previous
                )));
            }
        }
        previous = Some(path);
    }
    Ok(())
}

fn insert_decision(
    decisions: &mut HashMap<String, CurationDecision>,
    path: &str,
    decision: CurationDecision,
) -> Result<()> {
    if decisions.insert(path.to_string(), decision).is_some() {
        return Err(curation_invalid(format!(
            "curation.json 中 {path} 出现了多次决策"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Reading/writing the two control files
// ---------------------------------------------------------------------------

/// Atomically write `<site>/curation-pending.json` and fsync it (`§5.13`).
pub fn write_curation_pending(site_dir: &Path, pending: &CurationPending) -> Result<()> {
    pending.validate()?;
    let bytes = serde_json::to_vec(pending)
        .map_err(|error| site_invalid(format!("curation-pending.json 序列化失败：{error}")))?;
    match platform::atomic_write(&CurationPending::path_in(site_dir), &bytes) {
        Ok(()) => Ok(()),
        Err(error) if error.reason().is_some() => Err(error),
        Err(error) => Err(GrainError::io_reason(
            RESTORE_SITE_IO_REASON,
            format!("写 curation-pending.json 失败：{error}"),
        )),
    }
}

/// Read + validate `<site>/curation-pending.json`. A missing/corrupt pending
/// file means this is not a resumable pending scene (`E_NOT_FOUND`) or a
/// damaged site (`E_IO`/site_invalid).
pub fn read_curation_pending(site_dir: &Path) -> Result<CurationPending> {
    let path = CurationPending::path_in(site_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(GrainError::not_found(
                "该 restore 现场没有 curation-pending.json，不是待梳理现场；\
                 请确认 restoreId 并重试",
            )
            .with_reason(RESUME_SITE_MISSING_REASON))
        }
        Err(error) => {
            return Err(site_invalid(format!(
                "读取 curation-pending.json 失败：{error}"
            )))
        }
    };
    let pending: CurationPending = serde_json::from_slice(&bytes).map_err(|error| {
        site_invalid(format!(
            "curation-pending.json 解析失败（v1 结构非法）：{error}"
        ))
    })?;
    pending.validate()?;
    Ok(pending)
}

/// Read + parse `<site>/curation.json`; a missing or unparsable file is
/// `E_INVALID`/`curation_invalid` (`§6.8`).
pub fn read_curation(site_dir: &Path) -> Result<Curation> {
    let path = Curation::path_in(site_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(curation_invalid(format!(
                "--resume 需要现场内的 {CURATION_FILE_NAME}：请按返回的 curationPath 写入后再执行 \
                 --resume（items/secrets 未列出的文件默认 add）"
            )))
        }
        Err(error) => {
            return Err(curation_invalid(format!(
                "读取 curation.json 失败：{error}"
            )))
        }
    };
    serde_json::from_slice(&bytes).map_err(|error| {
        curation_invalid(format!("curation.json 解析失败（v1 结构非法）：{error}"))
    })
}

// ---------------------------------------------------------------------------
// Pending-site discovery
// ---------------------------------------------------------------------------

/// Locate the pending restore site for `restore_id` and read its
/// `curation-pending.json`.
///
/// Phase 1 allocates `<restoreId>` or, when a finished site with that name
/// already exists, `<restoreId>-2`, `<restoreId>-3`… (§5.10); resume scans for
/// the pending one. A missing pending scene is `E_NOT_FOUND`/`site_missing`.
pub fn find_pending_site(
    data_dir: &DataDir,
    restore_id: &str,
) -> Result<(RestoreSite, CurationPending)> {
    if !is_lower_hex(restore_id, RESTORE_ID_HEX_LEN) {
        return Err(GrainError::invalid_field(
            "resume",
            format!(
                "restoreId 必须是 {RESTORE_ID_HEX_LEN} 个十六进制字符（小写），实际 {restore_id:?}"
            ),
        ));
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    for path in restore_site_dirs(data_dir)? {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let matches = name == restore_id
            || name
                .strip_prefix(restore_id)
                .and_then(|suffix| suffix.strip_prefix('-'))
                .is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.chars().all(|ch| ch.is_ascii_digit())
                });
        if !matches {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        if !CurationPending::path_in(&path).is_file() {
            continue;
        }
        candidates.push(path);
    }
    // Prefer the exact (suffix-free) name, then the lowest suffix.
    candidates.sort();
    let Some(path) = candidates.into_iter().next() else {
        return Err(GrainError::not_found(format!(
            "找不到 restoreId={restore_id} 的待梳理现场（.grain/backup-restore/{restore_id}…）；\
             请先用 --curate 生成待梳理现场，或确认 restoreId"
        ))
        .with_reason(RESUME_SITE_MISSING_REASON));
    };
    let pending = read_curation_pending(&path)?;
    if pending.restore_id != restore_id {
        return Err(site_invalid(format!(
            "restore 现场的 curation-pending.json restoreId={} 与请求的 {restore_id} 不一致",
            pending.restore_id
        )));
    }
    Ok((RestoreSite::from_directory(path, restore_id), pending))
}

// ---------------------------------------------------------------------------
// Site content re-verification
// ---------------------------------------------------------------------------

/// Rebuild the package content set from the pending site and prove it still
/// matches `curation-pending.json` (`fileCount`/`bytes`/`sourceSetSha256`).
///
/// The site is only protected by `.grain` permissions; a tampered/missing file
/// would otherwise import corrupted bytes, so both phases are bound by the same
/// `sourceSetSha256` and any disagreement is `E_IO`/`site_invalid` with zero
/// writes.
fn package_files_from_site(
    content_dir: &Path,
    pending: &CurationPending,
) -> Result<Vec<PackageFile>> {
    let paths = super::extract::collect_extracted_paths(content_dir)?;
    let mut files: Vec<PackageFile> = Vec::with_capacity(paths.len());
    let mut total_bytes: u64 = 0;
    for path in paths {
        let classification = super::paths::classify(&path)?;
        let absolute = content_dir.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let metadata = fs::symlink_metadata(&absolute)
            .map_err(|error| site_invalid(format!("读取现场内容失败（{path}）：{error}")))?;
        let bytes = metadata.len();
        let sha256 = sha256_file(&absolute)
            .map_err(|error| site_invalid(format!("校验现场内容失败（{path}）：{error}")))?;
        total_bytes += bytes;
        files.push(PackageFile {
            path,
            sha256,
            bytes,
            domain: classification.domain(),
        });
    }
    if files.len() as u64 != pending.file_count || total_bytes != pending.bytes {
        return Err(site_invalid(format!(
            "待梳理现场内容与 curation-pending.json 不符：期望 {} 个文件 / {} 字节，实际 {} 个 / {} 字节；\
             现场可能被改动，未导入任何内容",
            pending.file_count,
            pending.bytes,
            files.len(),
            total_bytes
        )));
    }
    let source_set = super::source_set_sha256(&files);
    if source_set != pending.source_set_sha256 {
        return Err(site_invalid(
            "待梳理现场内容的 sourceSetSha256 与 curation-pending.json 不符；\
             现场可能被改动，未导入任何内容",
        ));
    }
    Ok(files)
}

/// Package content counts with the same口径 as the export manifest / merge result
/// (verify W3): `notes` = `notes/**` entries, `secrets` = every other content
/// entry including `secrets/.vault/**` (vault control files are content entries
/// in the manifest but have no `files` row, so counting only `domain=Some`
/// under-counted them on `--resume`).
fn package_counts(files: &[PackageFile]) -> BackupCounts {
    let notes = files
        .iter()
        .filter(|file| file.path.starts_with("notes/"))
        .count() as u64;
    let files = files.len() as u64;
    BackupCounts {
        notes,
        secrets: files - notes,
        files,
    }
}

// ---------------------------------------------------------------------------
// Engine entry points
// ---------------------------------------------------------------------------

impl Engine {
    /// `backup import --curate --from <pkg>` phase 1 (task 7.1): verify the
    /// package, extract it into a fresh restore site, write
    /// `curation-pending.json` and return `restoreId` + `curationPath`
    /// (`awaiting:"curation"`).
    ///
    /// No write lock, no maintenance gate, no user-data mutation: the whole
    /// phase only creates `.grain/backup-restore/<restoreId>/`. Any failure
    /// removes the site again (`§5.10` cleanup rule).
    pub fn import_curate(&self, from: &Path) -> Result<ImportResult> {
        let limits = ImportLimits::from_settings(&self.effective_settings());
        let package = BackupPackage::open(from, limits)?;
        let restore_id = restore_id_for(&package).to_string();
        let site = create_restore_site(self.data_dir(), &restore_id)?;
        if let Err(error) = self.prepare_curation_site(&package, &site) {
            let _ = remove_restore_site(site.path());
            return Err(error);
        }
        Ok(ImportResult {
            restore_id: site.restore_id().to_string(),
            mode: ImportMode::Merge,
            counts: package.counts(),
            skipped: None,
            curation_path: Some(Curation::path_in(site.path()).display().to_string()),
            awaiting: Some("curation".to_string()),
            recovered_authority: false,
        })
    }

    /// Phase-1 read-only work: extract + every merge package check, then the
    /// pending marker. Deliberately no journal and no user-data write.
    fn prepare_curation_site(&self, package: &BackupPackage, site: &RestoreSite) -> Result<()> {
        let content_dir = site.data_path();
        let extracted = package.extract_to(&content_dir)?;
        // Same read-only package checks a merge runs before the first write.
        let _ = validate_package_secret_shells(&content_dir, &extracted.files)?;
        let package_vault = validate_package_vault(&content_dir)?;
        // Validation only: the target vault rule is re-evaluated by `--resume`
        // against the then-current state (§6.8: no snapshot promise between the
        // phases). A package that can never be merged is rejected now so the
        // operator does not curate a package that cannot be applied.
        let _ = plan_vault_adoption(self.data_dir(), package_vault.as_ref(), ImportMode::Merge)?;
        validate_package_notes(&content_dir, &extracted.files)?;
        let pending = CurationPending::new(
            site.restore_id(),
            package.package_sha256(),
            Some(package.manifest_sha256().to_string()),
            package.source_set_sha256(),
            now_rfc3339(),
            package.files().len() as u64,
            package.total_bytes(),
        );
        write_curation_pending(site.path(), &pending)?;
        // Debug-only crash matrix (`§11.1`, task 10.5): park after the pending
        // marker is durable so an external kill proves the between-phases crash
        // rule (startup recovery preserves a `curation-pending.json` site).
        super::curate_crash_seam();
        Ok(())
    }

    /// `backup import --resume <restoreId>` phase 2 (tasks 7.2–7.4): apply a
    /// bound `curation.json` with merge write semantics (`add` never conflicts,
    /// `skip` is absent, `replace` overwrites with the previous bytes in the
    /// trash). On success the site (and pending marker) are removed.
    ///
    /// The caller owns writer serialization exactly like [`Engine::import_merge`]
    /// (daemon writer thread / `--offline` exclusive lock).
    pub fn resume_curation(&self, restore_id: &str) -> Result<ImportResult> {
        let (site, pending) = find_pending_site(self.data_dir(), restore_id)?;
        let content_dir = site.data_path();
        // 7.2: parse + shape first, then the binding against the pending site.
        let curation = read_curation(site.path())?;
        curation.validate_shape()?;
        curation.verify_binding(&pending)?;
        // Re-verify the extracted bytes the pending marker committed to.
        let files = package_files_from_site(&content_dir, &pending)?;
        let decisions = curation.resolve_decisions(&files)?;

        // ---- read-only pre-check against the current target state ------------
        let secret_shells = validate_package_secret_shells(&content_dir, &files)?;
        let package_vault = validate_package_vault(&content_dir)?;
        let adoption =
            plan_vault_adoption(self.data_dir(), package_vault.as_ref(), ImportMode::Merge)?;
        ensure_secret_vault_consistency(self, &secret_shells, package_vault.as_ref())?;
        let mut target = TargetIndex::build(self)?;
        let plan = plan_curation(self, &mut target, &files, &decisions)?;

        // ---- write phase -----------------------------------------------------
        let written = self.write_merge_plan(&content_dir, &plan, adoption)?;
        self.cleanup_resumed_site(&site);
        // W2 / `§7.4`: `skipped` is omitted when nothing was skipped.
        let skipped = written.counts.skipped_total();
        Ok(ImportResult {
            restore_id: site.restore_id().to_string(),
            mode: ImportMode::Merge,
            counts: package_counts(&files),
            skipped: (skipped > 0).then_some(skipped),
            curation_path: None,
            awaiting: None,
            recovered_authority: false,
        })
    }

    /// Remove a resumed site; a cleanup failure must not fail the import (the
    /// data is committed) but the pending marker is removed first so a leftover
    /// directory is cleaned by startup recovery instead of being preserved as a
    /// pending scene forever (`§5.10`).
    fn cleanup_resumed_site(&self, site: &RestoreSite) {
        if remove_restore_site(site.path()).is_ok() {
            return;
        }
        let _ = fs::remove_file(CurationPending::path_in(site.path()));
        let _ = fs::remove_file(Curation::path_in(site.path()));
        let line = serde_json::json!({
            "v": 1,
            "ts": now_rfc3339(),
            "event": "import.curation_site_cleanup_failed",
            "site": site.name(),
        });
        self.emit_log_line(&line.to_string());
    }
}

/// `E_INVALID`/`curation_invalid` (`§7.5`).
fn curation_invalid(message: impl Into<String>) -> GrainError {
    GrainError::invalid(message).with_reason(CURATION_INVALID_REASON)
}

/// `E_IO`/`site_invalid` (`§7.5`): restore-site control file or content damage.
fn site_invalid(message: impl Into<String>) -> GrainError {
    GrainError::io_reason(RESTORE_SITE_INVALID_REASON, message)
}

#[cfg(test)]
#[path = "curate_tests.rs"]
mod tests;
