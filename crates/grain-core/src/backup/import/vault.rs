//! Package vault validation and adoption (`docs/architecture.md` §5.13/§6.8;
//! design D6; OpenSpec change `p2-backup-restore`, tasks 6.1 + 6.2).
//!
//! A backup package carries `secrets/.vault/**` byte-for-byte (only the backup
//! package includes vault metadata; shares never do). Import never decrypts it,
//! but before adopting it the structure is validated exactly like the read path:
//! `meta.json` v1 with a well-formed `vaultId`, at least one `wraps/<id>.json`
//! v1 whose file name matches the embedded id, the documented wrap-type/KDF
//! pairing, the AES-GCM nonce/tag/data lengths and the KDF reader limits (no
//! argon2 derivation starts on a hostile wrap).
//!
//! Adoption rules (§6.8):
//!
//! | target vault | package vault | merge | replace |
//! |---|---|---|---|
//! | none | present | adopt after validation | adopt after validation |
//! | same `vaultId` | present | keep target, skip package vault files | keep (old dirs move to backup) |
//! | different `vaultId` | present | `E_CONFLICT` / `vault_conflict`, zero writes | adopt package vault wholesale (`--yes`) |
//!
//! [`plan_vault_adoption`] computes the rule from the target and package state;
//! [`apply_vault_adoption`] performs the file-level adoption that does **not**
//! depend on the replace directory swap (the `Adopt` case and the session
//! invalidation) and returns the outcome 5.x replace wiring needs. The replace
//! directory swap itself (`notes/`/`secrets/` → `.grain/backup-<ts>/`) belongs to
//! the replace writer phase; `Replace` only invalidates the in-memory session
//! and reports the adopted id, so the old DEK can never be used against the new
//! vault files (`§6.8` + task 6.2).

use std::fs;
use std::path::{Path, PathBuf};

use crate::engine::Engine;
use crate::error::{ErrorContext, GrainError, Result};
use crate::layout::DataDir;
use crate::platform;
use crate::vault::crypto::{VAULT_ID_HEX, WRAP_ID_HEX};
use crate::vault::format::{
    self, MetaV1, WrapV1, FORMAT_VERSION, META_FILE_NAME, VAULT_DIR_NAME, WRAPS_DIR_NAME,
};
use crate::vault::kdf;

use super::manifest::is_lower_hex;
use super::{ImportMode, RESTORE_SITE_IO_REASON, VAULT_CONFLICT_REASON, VAULT_INVALID_REASON};

/// Package-relative directory holding the vault ciphertext metadata (§5.13).
pub const PACKAGE_VAULT_RELATIVE: &str = "secrets/.vault";
/// Defensive cap for one control file inside a package vault (a real
/// `meta.json`/wrap is a few hundred bytes; the package limit is 64 MiB per
/// file, but parsing a huge hostile wrap is pointless).
const MAX_VAULT_CONTROL_BYTES: u64 = 1024 * 1024;

/// One structurally valid vault carried by a package (still ciphertext only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageVault {
    pub vault_id: String,
    pub meta: MetaV1,
    pub wraps: Vec<WrapV1>,
}

/// Computed adoption rule (`§6.8` vault rules).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultAdoptionPlan {
    /// The package carries no vault: target vault (if any) is untouched.
    NoPackageVault,
    /// Target has no vault: adopt the validated package vault.
    Adopt,
    /// Same `vaultId`: keep the target vault, skip the package vault files.
    Keep,
    /// Different `vaultId` in replace mode: adopt the package vault wholesale.
    Replace,
}

impl VaultAdoptionPlan {
    pub const fn as_str(self) -> &'static str {
        match self {
            VaultAdoptionPlan::NoPackageVault => "none",
            VaultAdoptionPlan::Adopt => "adopt",
            VaultAdoptionPlan::Keep => "keep",
            VaultAdoptionPlan::Replace => "replace",
        }
    }
}

/// Result of applying an adoption plan (5.x replace wiring consumes it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultAdoptionOutcome {
    pub plan: VaultAdoptionPlan,
    /// Vault id that is/will be effective after the import.
    pub vault_id: Option<String>,
    /// True when package vault files were adopted (or are being adopted by the
    /// caller's directory swap for `Replace`).
    pub adopted: bool,
    /// True when an in-memory session was invalidated (task 6.2).
    pub session_invalidated: bool,
}

/// Validate the package's `secrets/.vault/**` (no decryption, no derivation).
///
/// `Ok(None)` means the package carries no vault. Any structural violation is
/// `E_INVALID`/`vault_invalid`; a future version is `E_UNSUPPORTED` (§5.12).
pub fn validate_package_vault(content_dir: &Path) -> Result<Option<PackageVault>> {
    let root = content_dir.join("secrets").join(VAULT_DIR_NAME);
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(vault_invalid(format!(
                "读取包内 {PACKAGE_VAULT_RELATIVE} 失败：{error}"
            )))
        }
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(vault_invalid(format!(
                    "包内 {PACKAGE_VAULT_RELATIVE} 必须是普通目录，不接受符号链接"
                )));
            }
        }
    }

    // The only documented entries are `meta.json` and `wraps/`; anything else
    // would be copied into the data directory unvalidated.
    let mut meta_path: Option<PathBuf> = None;
    let mut wraps_dir: Option<PathBuf> = None;
    for entry in fs::read_dir(&root).map_err(|error| {
        vault_invalid(format!("读取包内 {PACKAGE_VAULT_RELATIVE} 失败：{error}"))
    })? {
        let entry = entry.map_err(|error| {
            vault_invalid(format!("读取包内 {PACKAGE_VAULT_RELATIVE} 失败：{error}"))
        })?;
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        match name.as_str() {
            META_FILE_NAME => meta_path = Some(path),
            WRAPS_DIR_NAME => wraps_dir = Some(path),
            _ => {
                return Err(vault_invalid(format!(
                    "包内 {PACKAGE_VAULT_RELATIVE} 含未定义条目 {name:?}（只允许 {META_FILE_NAME} 与 {WRAPS_DIR_NAME}/）"
                )))
            }
        }
    }
    let meta_path = meta_path.ok_or_else(|| {
        vault_invalid(format!(
            "包内 {PACKAGE_VAULT_RELATIVE} 缺少 {META_FILE_NAME}（§5.13）"
        ))
    })?;
    let meta_bytes = read_control_file(&meta_path, META_FILE_NAME)?;
    let meta: MetaV1 = serde_json::from_slice(&meta_bytes).map_err(|error| {
        vault_invalid(format!(
            "包内 {META_FILE_NAME} 解析失败（v1 结构非法）：{error}"
        ))
    })?;
    if meta.v > FORMAT_VERSION {
        return Err(GrainError::unsupported(format!(
            "包内 {META_FILE_NAME} 版本 {} 高于当前支持的 v{FORMAT_VERSION}；请升级 Grain 后重试",
            meta.v
        )));
    }
    map_control_validation(meta.validate(), META_FILE_NAME)?;
    if !is_lower_hex(&meta.vault_id, VAULT_ID_HEX) {
        return Err(vault_invalid(format!(
            "包内 {META_FILE_NAME} vaultId 必须是 {VAULT_ID_HEX} 个十六进制字符（小写）"
        )));
    }

    let wraps_dir = wraps_dir.ok_or_else(|| {
        vault_invalid(format!(
            "包内 {PACKAGE_VAULT_RELATIVE} 缺少 {WRAPS_DIR_NAME}/（§5.13）"
        ))
    })?;
    let metadata = fs::symlink_metadata(&wraps_dir)
        .map_err(|error| vault_invalid(format!("读取包内 {WRAPS_DIR_NAME} 目录失败：{error}")))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(vault_invalid(format!(
            "包内 {WRAPS_DIR_NAME} 必须是普通目录，不接受符号链接"
        )));
    }
    let mut wrap_paths: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(&wraps_dir)
        .map_err(|error| vault_invalid(format!("读取包内 {WRAPS_DIR_NAME} 目录失败：{error}")))?
    {
        let entry = entry.map_err(|error| {
            vault_invalid(format!("读取包内 {WRAPS_DIR_NAME} 目录失败：{error}"))
        })?;
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if !name.ends_with(".json") {
            return Err(vault_invalid(format!(
                "包内 {WRAPS_DIR_NAME}/ 含未定义文件 {name:?}"
            )));
        }
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| vault_invalid(format!("读取包内 wrap 文件失败：{error}")))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(vault_invalid(format!(
                "包内 {WRAPS_DIR_NAME}/{name} 必须是普通文件"
            )));
        }
        wrap_paths.push(path);
    }
    if wrap_paths.is_empty() {
        return Err(vault_invalid(format!(
            "包内 {WRAPS_DIR_NAME}/ 没有任何 wrap；vault 无法解锁，拒绝采纳"
        )));
    }
    wrap_paths.sort();
    let mut wraps = Vec::with_capacity(wrap_paths.len());
    for path in wrap_paths {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let bytes = read_control_file(&path, &format!("{WRAPS_DIR_NAME}/{name}"))?;
        let wrap: WrapV1 = serde_json::from_slice(&bytes).map_err(|error| {
            vault_invalid(format!(
                "包内 {WRAPS_DIR_NAME}/{name} 解析失败（v1 结构非法）：{error}"
            ))
        })?;
        map_control_validation(wrap.validate(), &format!("{WRAPS_DIR_NAME}/{name}"))?;
        map_control_validation(
            kdf::validate_kdf_spec(&wrap.kdf),
            &format!("{WRAPS_DIR_NAME}/{name} 的 KDF"),
        )?;
        let stem = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        if !is_lower_hex(&stem, WRAP_ID_HEX) || wrap.id != stem {
            return Err(vault_invalid(format!(
                "包内 {WRAPS_DIR_NAME}/{name} 的 id 与文件名不一致或不是 {WRAP_ID_HEX} 个十六进制字符"
            )));
        }
        wraps.push(wrap);
    }
    Ok(Some(PackageVault {
        vault_id: meta.vault_id.clone(),
        meta,
        wraps,
    }))
}

/// Compute the documented adoption rule (`§6.8`).
pub fn plan_vault_adoption(
    data_dir: &DataDir,
    package_vault: Option<&PackageVault>,
    mode: ImportMode,
) -> Result<VaultAdoptionPlan> {
    let target = format::read_meta(data_dir)?;
    match (target, package_vault) {
        (None, None) => Ok(VaultAdoptionPlan::NoPackageVault),
        (Some(_), None) => Ok(VaultAdoptionPlan::Keep),
        (None, Some(_)) => Ok(VaultAdoptionPlan::Adopt),
        (Some(target), Some(package)) => {
            if target.vault_id == package.vault_id {
                return Ok(VaultAdoptionPlan::Keep);
            }
            if mode == ImportMode::Merge {
                return Err(GrainError::conflict(format!(
                    "备份包属于另一个密码库（vaultId {}…），与目标密码库（vaultId {}…）不同；\
                     merge 拒绝导入，请改用 --mode replace --yes 或导出目标密码库的备份",
                    short_id(&package.vault_id),
                    short_id(&target.vault_id),
                ))
                .with_context(ErrorContext {
                    path: Some(PACKAGE_VAULT_RELATIVE.to_string()),
                    reason: Some(VAULT_CONFLICT_REASON.to_string()),
                    ..Default::default()
                }));
            }
            Ok(VaultAdoptionPlan::Replace)
        }
    }
}

/// Apply an adoption plan.
///
/// - `NoPackageVault`/`Keep`: nothing is written; the target vault stays
///   byte-identical and no session is invalidated.
/// - `Adopt`: the validated package vault directory is moved into
///   `secrets/.vault/`, private permissions are applied and the in-memory vault
///   session is invalidated (task 6.2); the caller has already validated the
///   target has no vault.
/// - `Replace`: the replace writer owns the directory swap; this call only
///   invalidates the in-memory session and reports the adopted package vault id,
///   so no old DEK can decrypt the new files.
pub fn apply_vault_adoption(
    engine: &Engine,
    content_dir: &Path,
    plan: VaultAdoptionPlan,
) -> Result<VaultAdoptionOutcome> {
    let data_dir = engine.data_dir();
    match plan {
        VaultAdoptionPlan::NoPackageVault => Ok(VaultAdoptionOutcome {
            plan,
            vault_id: format::read_meta(data_dir)?.map(|meta| meta.vault_id),
            adopted: false,
            session_invalidated: false,
        }),
        VaultAdoptionPlan::Keep => Ok(VaultAdoptionOutcome {
            plan,
            vault_id: format::read_meta(data_dir)?.map(|meta| meta.vault_id),
            adopted: false,
            session_invalidated: false,
        }),
        VaultAdoptionPlan::Adopt => {
            let package = validate_package_vault(content_dir)?.ok_or_else(|| {
                vault_invalid("采纳计划要求包内 vault，但包内没有 secrets/.vault/")
            })?;
            let source = content_dir.join("secrets").join(VAULT_DIR_NAME);
            let target = format::vault_dir(data_dir);
            match fs::symlink_metadata(&target) {
                Ok(_) => {
                    return Err(GrainError::conflict(
                        "目标数据目录已存在密码库，采纳计划已过期；请重新预检",
                    )
                    .with_reason(VAULT_CONFLICT_REASON))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(vault_io(format!("读取目标 vault 状态失败：{error}"))),
            }
            format::ensure_private_dir(&data_dir.secrets_dir())?;
            fs::rename(&source, &target)
                .map_err(|error| vault_io(format!("采纳包内 vault 失败：{error}")))?;
            platform::persist_parent_after_rename(&target)?;
            secure_vault_tree(&target)?;
            engine.invalidate_vault_session();
            Ok(VaultAdoptionOutcome {
                plan,
                vault_id: Some(package.vault_id),
                adopted: true,
                session_invalidated: true,
            })
        }
        VaultAdoptionPlan::Replace => {
            let package = validate_package_vault(content_dir)?.ok_or_else(|| {
                vault_invalid("replace 采纳计划要求包内 vault，但包内没有 secrets/.vault/")
            })?;
            // The caller (5.x replace writer) has already moved the old
            // `secrets/` aside and landed the package `secrets/` directory. Raw
            // package bytes need the documented private permissions, and the
            // in-memory DEK must be dropped before anything reads the new vault.
            format::ensure_private_dir(&data_dir.secrets_dir())?;
            let target = format::vault_dir(data_dir);
            if target.is_dir() {
                secure_vault_tree(&target)?;
            }
            engine.invalidate_vault_session();
            Ok(VaultAdoptionOutcome {
                plan,
                vault_id: Some(package.vault_id),
                adopted: true,
                session_invalidated: true,
            })
        }
    }
}

fn read_control_file(path: &Path, label: &str) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| vault_invalid(format!("读取包内 {label} 失败：{error}")))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(vault_invalid(format!("包内 {label} 必须是普通文件")));
    }
    if metadata.len() > MAX_VAULT_CONTROL_BYTES {
        return Err(vault_invalid(format!(
            "包内 {label} 超过 {MAX_VAULT_CONTROL_BYTES} 字节防御上限"
        )));
    }
    fs::read(path).map_err(|error| vault_invalid(format!("读取包内 {label} 失败：{error}")))
}

/// Keep `E_UNSUPPORTED` (future versions); re-attribute every other failure to
/// the package-vault contract so a hostile package is `E_INVALID` with a reason.
fn map_control_validation(error: Result<()>, label: &str) -> Result<()> {
    match error {
        Ok(()) => Ok(()),
        Err(error) if error.code == crate::error::ErrorCode::Unsupported => Err(error),
        Err(error) => Err(vault_invalid(format!(
            "包内 {PACKAGE_VAULT_RELATIVE} 的 {label} 非法（{}）",
            error.message
        ))),
    }
}

/// Apply private permissions to a freshly adopted vault tree (`§8.3`).
///
/// `pub(super)` so the replace writer (task 5.2) can harden the package vault
/// that landed with the swapped `secrets/` directory.
pub(super) fn secure_vault_tree(vault_dir: &Path) -> Result<()> {
    format::ensure_private_dir(vault_dir)?;
    for path in [
        vault_dir.join(META_FILE_NAME),
        vault_dir.join(WRAPS_DIR_NAME),
    ] {
        if path.is_dir() {
            format::ensure_private_dir(&path)?;
        }
    }
    let wraps_dir = vault_dir.join(WRAPS_DIR_NAME);
    let mut files = vec![vault_dir.join(META_FILE_NAME)];
    for entry in fs::read_dir(&wraps_dir)
        .map_err(|error| vault_io(format!("读取采纳后的 wraps 目录失败：{error}")))?
    {
        let entry = entry.map_err(|error| vault_io(format!("读取采纳后的 wraps 失败：{error}")))?;
        if entry.path().is_file() {
            files.push(entry.path());
        }
    }
    for file in files {
        if !file.exists() {
            continue;
        }
        platform::set_private_perms(&file, false)?;
        platform::verify_private(&file, false)?;
    }
    platform::persist_parent_after_rename(vault_dir)
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn vault_invalid(message: impl Into<String>) -> GrainError {
    GrainError::invalid(message).with_reason(VAULT_INVALID_REASON)
}

fn vault_io(message: impl Into<String>) -> GrainError {
    GrainError::io_reason(RESTORE_SITE_IO_REASON, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::Once;

    use crate::audit::AuditChannel;
    use crate::config::Settings;
    use crate::error::ErrorCode;
    use crate::secrets::SecretField;
    use crate::types::HealthState;
    use crate::vault::{Credential, UnlockCredential};
    use tempfile::tempdir;

    const PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";
    const OTHER_PASSWORD: &str = "Another-Correct-Horse-Battery-7!";

    /// Debug-build test hooks shared with the vault/engine tests: in-memory
    /// keyring (no OS credential store) and a temporary machine-level agent dir.
    fn install_env() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let agent_dir = std::env::temp_dir()
                .join(format!("grain-import-vault-agent-{}", std::process::id()));
            std::fs::create_dir_all(&agent_dir).expect("agent test dir");
            std::env::set_var(crate::vault::keyring::KEYRING_TEST_ENV, "memory");
            std::env::set_var(crate::vault::agent::AGENT_DIR_ENV, &agent_dir);
        });
    }

    struct Harness {
        _dir: tempfile::TempDir,
        engine: Engine,
    }

    fn harness() -> Harness {
        install_env();
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        let engine = Engine::open_with_settings(data, Settings::new()).unwrap();
        engine.set_lifecycle(HealthState::Ready);
        Harness { _dir: dir, engine }
    }

    fn harness_with_vault(password: &str) -> Harness {
        let harness = harness();
        harness.engine.vault().init(password, None).unwrap();
        harness
    }

    /// Copy `<source>/.vault` (only the vault metadata) into a package content
    /// directory as `secrets/.vault`.
    fn package_with_vault(source: &Harness) -> tempfile::TempDir {
        let content = tempdir().unwrap();
        let from = format::vault_dir(source.engine.data_dir());
        let to = content.path().join("secrets").join(VAULT_DIR_NAME);
        copy_dir(&from, &to);
        content
    }

    fn copy_dir(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), &target).unwrap();
            }
        }
    }

    fn target_vault_id(engine: &Engine) -> Option<String> {
        engine.vault().status().unwrap().vault_id
    }

    fn replace_json(path: &Path, mutate: impl FnOnce(&mut serde_json::Value)) {
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        mutate(&mut value);
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    }

    fn assert_vault_invalid(result: Result<Option<PackageVault>>) {
        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
        assert_eq!(error.reason(), Some(VAULT_INVALID_REASON), "{error:?}");
    }

    // -----------------------------------------------------------------------
    // Task 6.1: package vault validation
    // -----------------------------------------------------------------------

    #[test]
    fn valid_package_vault_is_accepted_and_a_missing_one_is_none() {
        let source = harness_with_vault(PASSWORD);
        let content = package_with_vault(&source);
        let vault = validate_package_vault(content.path()).unwrap().unwrap();
        assert_eq!(
            vault.vault_id,
            target_vault_id(&source.engine).unwrap(),
            "包内 vaultId 来自 meta.json"
        );
        assert_eq!(vault.meta.v, 1);
        assert!(!vault.wraps.is_empty());

        let empty = tempdir().unwrap();
        assert!(validate_package_vault(empty.path()).unwrap().is_none());
    }

    #[test]
    fn invalid_package_vaults_are_rejected() {
        let source = harness_with_vault(PASSWORD);
        let meta_path = |content: &Path| {
            content
                .join("secrets")
                .join(VAULT_DIR_NAME)
                .join(META_FILE_NAME)
        };
        let wrap_path = |content: &Path| {
            let dir = content
                .join("secrets")
                .join(VAULT_DIR_NAME)
                .join(WRAPS_DIR_NAME);
            let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            entries.sort();
            entries.remove(0)
        };
        // A real vault has more than one wrap (password + recovery); the KDF
        // limit case must target the argon2id password wrap.
        let password_wrap_path = |content: &Path| {
            let dir = content
                .join("secrets")
                .join(VAULT_DIR_NAME)
                .join(WRAPS_DIR_NAME);
            let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            entries.sort();
            entries
                .into_iter()
                .find(|path| {
                    let value: serde_json::Value =
                        serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                    value["type"] == serde_json::json!("password")
                })
                .expect("password wrap")
        };

        // meta.json missing while `.vault/` exists.
        let content = package_with_vault(&source);
        fs::remove_file(meta_path(content.path())).unwrap();
        assert_vault_invalid(validate_package_vault(content.path()));

        // meta.json v=2 → E_UNSUPPORTED.
        let content = package_with_vault(&source);
        replace_json(&meta_path(content.path()), |value| {
            value["v"] = serde_json::json!(2)
        });
        let error = validate_package_vault(content.path()).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);

        // meta.json bad vaultId.
        let content = package_with_vault(&source);
        replace_json(&meta_path(content.path()), |value| {
            value["vaultId"] = serde_json::json!("not-a-vault-id")
        });
        assert_vault_invalid(validate_package_vault(content.path()));

        // wrap with a mismatched type/KDF pairing (password + raw).
        let content = package_with_vault(&source);
        let wrap = wrap_path(content.path());
        replace_json(&wrap, |value| {
            value["type"] = serde_json::json!("password");
            value["kdf"] = serde_json::json!({"algo": "raw"});
        });
        assert_vault_invalid(validate_package_vault(content.path()));

        // KDF parameters above the reader limits (argon2id m > 1 GiB) on the
        // password wrap.
        let content = package_with_vault(&source);
        let wrap = password_wrap_path(content.path());
        replace_json(&wrap, |value| {
            value["kdf"]["m"] = serde_json::json!(2_000_000u64);
        });
        assert_vault_invalid(validate_package_vault(content.path()));

        // Missing required wrap field.
        let content = package_with_vault(&source);
        let wrap = wrap_path(content.path());
        replace_json(&wrap, |value| {
            value.as_object_mut().unwrap().remove("nonce");
        });
        assert_vault_invalid(validate_package_vault(content.path()));

        // Undefined file inside `.vault/` would be copied unvalidated.
        let content = package_with_vault(&source);
        fs::write(
            content
                .path()
                .join("secrets")
                .join(VAULT_DIR_NAME)
                .join("extra.json"),
            b"{}",
        )
        .unwrap();
        assert_vault_invalid(validate_package_vault(content.path()));

        // Empty wraps directory: unusable vault.
        let content = package_with_vault(&source);
        let wraps = content
            .path()
            .join("secrets")
            .join(VAULT_DIR_NAME)
            .join(WRAPS_DIR_NAME);
        for entry in fs::read_dir(&wraps).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }
        assert_vault_invalid(validate_package_vault(content.path()));
    }

    // -----------------------------------------------------------------------
    // Task 6.1: the three adoption paths
    // -----------------------------------------------------------------------

    #[test]
    fn path_one_target_without_vault_adopts_and_unlocks_with_the_package_password() {
        let source = harness_with_vault(PASSWORD);
        let source_id = target_vault_id(&source.engine).unwrap();
        let content = package_with_vault(&source);

        let target = harness();
        assert!(target_vault_id(&target.engine).is_none());
        let vault = validate_package_vault(content.path()).unwrap();
        let plan = plan_vault_adoption(target.engine.data_dir(), vault.as_ref(), ImportMode::Merge)
            .unwrap();
        assert_eq!(plan, VaultAdoptionPlan::Adopt);

        let outcome = apply_vault_adoption(&target.engine, content.path(), plan).unwrap();
        assert_eq!(outcome.vault_id.as_deref(), Some(source_id.as_str()));
        assert!(outcome.adopted);
        assert!(outcome.session_invalidated);

        let status = target.engine.vault().status().unwrap();
        assert!(status.exists);
        assert!(status.locked, "采纳后不自动解锁");
        assert_eq!(status.vault_id.as_deref(), Some(source_id.as_str()));
        // The package vault moved out of the site (replace/merge will clean the
        // rest of the site).
        assert!(!content.path().join("secrets").join(VAULT_DIR_NAME).exists());
        // The imported vault is usable with the package password.
        target
            .engine
            .vault()
            .unlock(&UnlockCredential::password(PASSWORD))
            .expect("adopted vault must unlock with the package password");
        assert!(!target.engine.vault().status().unwrap().locked);
    }

    #[test]
    fn path_two_same_vault_id_keeps_the_target_byte_identically() {
        let target = harness_with_vault(PASSWORD);
        let target_vault = format::vault_dir(target.engine.data_dir());
        let before = snapshot_tree(&target_vault);
        let content = package_with_vault(&target);

        let vault = validate_package_vault(content.path()).unwrap();
        let plan = plan_vault_adoption(target.engine.data_dir(), vault.as_ref(), ImportMode::Merge)
            .unwrap();
        assert_eq!(plan, VaultAdoptionPlan::Keep);
        let outcome = apply_vault_adoption(&target.engine, content.path(), plan).unwrap();
        assert!(!outcome.adopted);
        assert!(!outcome.session_invalidated, "同 vault 保留会话");
        assert_eq!(outcome.vault_id, target_vault_id(&target.engine));
        assert_eq!(
            before,
            snapshot_tree(&target_vault),
            "目标 vault 必须字节不变"
        );
        assert!(
            content.path().join("secrets").join(VAULT_DIR_NAME).exists(),
            "包内 vault 不被复制"
        );

        // A package without a vault is also a no-op.
        let plan =
            plan_vault_adoption(target.engine.data_dir(), None, ImportMode::Replace).unwrap();
        assert_eq!(plan, VaultAdoptionPlan::Keep);
    }

    #[test]
    fn path_three_a_different_vault_conflicts_in_merge_and_replaces_with_yes() {
        let target = harness_with_vault(PASSWORD);
        let source = harness_with_vault(OTHER_PASSWORD);
        assert_ne!(
            target_vault_id(&target.engine),
            target_vault_id(&source.engine)
        );
        let content = package_with_vault(&source);
        let vault = validate_package_vault(content.path()).unwrap();
        let target_vault = format::vault_dir(target.engine.data_dir());
        let before = snapshot_tree(&target_vault);

        let error =
            plan_vault_adoption(target.engine.data_dir(), vault.as_ref(), ImportMode::Merge)
                .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
        assert_eq!(error.reason(), Some(VAULT_CONFLICT_REASON));
        assert_eq!(
            error.context().and_then(|context| context.path.as_deref()),
            Some(PACKAGE_VAULT_RELATIVE)
        );
        assert_eq!(before, snapshot_tree(&target_vault), "merge 冲突零写入");

        // Replace may adopt the package vault wholesale (the directory swap is
        // the 5.x writer's job; the stage-B adoption API invalidates the session
        // and reports the adopted id without touching the old directory yet).
        let plan = plan_vault_adoption(
            target.engine.data_dir(),
            vault.as_ref(),
            ImportMode::Replace,
        )
        .unwrap();
        assert_eq!(plan, VaultAdoptionPlan::Replace);
        let outcome = apply_vault_adoption(&target.engine, content.path(), plan).unwrap();
        assert!(outcome.adopted);
        assert!(outcome.session_invalidated);
        assert_eq!(outcome.vault_id, vault.as_ref().map(|v| v.vault_id.clone()));
        assert_eq!(
            before,
            snapshot_tree(&target_vault),
            "目录落位由 replace 负责"
        );
    }

    fn snapshot_tree(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    stack.push(path);
                } else {
                    let name = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    files.push((name, fs::read(&path).unwrap()));
                }
            }
        }
        files.sort();
        files
    }

    // -----------------------------------------------------------------------
    // Task 6.2: adopting/replacing invalidates the in-memory session
    // -----------------------------------------------------------------------

    #[test]
    fn replaced_vault_invalidates_old_session_and_new_unlock_reads() {
        // Old vault A with a readable entry.
        let target = harness_with_vault(PASSWORD);
        target
            .engine
            .vault()
            .unlock(&UnlockCredential::password(PASSWORD))
            .unwrap();
        let title = "替换后的密码";
        target
            .engine
            .secret_set(
                &Credential::HumanSession,
                title,
                vec![SecretField::new("password", "old-a-value")],
            )
            .unwrap();
        let old = target
            .engine
            .secret_get(&Credential::HumanSession, AuditChannel::Cli, title, None)
            .unwrap();
        assert_eq!(old.entry.fields[0].value, "old-a-value");

        // Package vault B (different vaultId) with the same title, encrypted
        // under B, built in its own temporary data directory.
        let source = harness_with_vault(OTHER_PASSWORD);
        source
            .engine
            .vault()
            .unlock(&UnlockCredential::password(OTHER_PASSWORD))
            .unwrap();
        source
            .engine
            .secret_set(
                &Credential::HumanSession,
                title,
                vec![SecretField::new("password", "new-b-value")],
            )
            .unwrap();
        let content = package_with_vault(&source);
        let source_id = target_vault_id(&source.engine).unwrap();
        // The adoption rule is computed from the target *before* the directory
        // swap (5.x computes it in its pre-check phase).
        let vault = validate_package_vault(content.path()).unwrap();
        let plan = plan_vault_adoption(
            target.engine.data_dir(),
            vault.as_ref(),
            ImportMode::Replace,
        )
        .unwrap();
        assert_eq!(plan, VaultAdoptionPlan::Replace);

        // Simulate the 5.x replace landing: old `secrets/` aside, package
        // `secrets/` (vault B + entry) in place, authority rebuilt for B bytes.
        let aside = target.engine.data_dir().root().join("old-secrets-test");
        fs::rename(target.engine.data_dir().secrets_dir(), &aside).unwrap();
        copy_dir(
            &source.engine.data_dir().secrets_dir(),
            &target.engine.data_dir().secrets_dir(),
        );
        let b_files = source.engine.authority().files().unwrap();
        for record in b_files
            .iter()
            .filter(|record| record.domain == crate::types::Domain::Secrets)
        {
            let bytes = source.engine.objects().get(&record.sha256).unwrap();
            let sha = target.engine.objects().put(&bytes).unwrap();
            target
                .engine
                .authority()
                .upsert_file(&crate::authority::FileRecord {
                    path: record.path.clone(),
                    domain: crate::types::Domain::Secrets,
                    sha256: sha,
                    size: bytes.len() as u64,
                    written_by: "import".to_string(),
                    written_at: "2026-12-08T00:00:00.000Z".to_string(),
                })
                .unwrap();
        }

        // content was copied, not moved: the package copy still has its vault.
        let outcome = apply_vault_adoption(&target.engine, content.path(), plan).unwrap();
        assert!(outcome.session_invalidated);
        assert_eq!(outcome.vault_id.as_deref(), Some(source_id.as_str()));

        // The old session cannot read any more (locked, not just mismatched).
        let status = target.engine.vault().status().unwrap();
        assert!(status.locked, "替换后旧会话必须失效");
        assert_eq!(status.vault_id.as_deref(), Some(source_id.as_str()));
        let error = target
            .engine
            .secret_get(&Credential::HumanSession, AuditChannel::Cli, title, None)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Auth, "{error:?}");

        // Explicit unlock with the new vault's password reads the new bytes.
        target
            .engine
            .vault()
            .unlock(&UnlockCredential::password(OTHER_PASSWORD))
            .expect("new vault unlock");
        let fresh = target
            .engine
            .secret_get(&Credential::HumanSession, AuditChannel::Cli, title, None)
            .unwrap();
        assert_eq!(fresh.entry.fields[0].value, "new-b-value");
    }
}
