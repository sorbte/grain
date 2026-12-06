//! v1 control-file formats for the password vault (`docs/architecture.md`
//! §5.11, §5.13, §8.2).
//!
//! Files:
//!
//! * `secrets/.vault/meta.json` — `{v,vaultId,createdAt}`, written once and
//!   never overwritten (its existence means "vault created");
//! * `secrets/.vault/wraps/<wrapId>.json` — one wrapped DEK per credential;
//! * `.grain/vault-state.json` — `{v,lockPending,updatedAt}`, rewritten on
//!   lock/unlock and preserving unknown keys;
//! * machine-level agent material — a wrap plus `label` and `fingerprint`;
//! * a keyfile — 48 raw bytes (`key 32 B || salt 16 B`).
//!
//! Reading rules (§5.13): UTF-8 JSON, unknown fields ignored, `v > 1` is
//! `E_UNSUPPORTED`, missing required fields / wrong types are `E_INVALID`, an
//! unparsable or truncated file is `E_IO` and is never overwritten. All writes
//! are atomic with post-create private-permission verification.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{GrainError, Result};
use crate::layout::DataDir;
use crate::platform;

use super::crypto::{
    self, decode_b64, encode_b64, is_hex, random_hex, KEYFILE_BYTES, KEY_BYTES, NONCE_BYTES,
    SALT_BYTES, TAG_BYTES, VAULT_ID_HEX, WRAP_ID_HEX,
};

/// Control-file format version (`§5.12`).
pub const FORMAT_VERSION: u32 = 1;
/// `secrets/.vault/` directory name.
pub const VAULT_DIR_NAME: &str = ".vault";
/// `meta.json` file name inside `secrets/.vault/`.
pub const META_FILE_NAME: &str = "meta.json";
/// `wraps/` directory name inside `secrets/.vault/`.
pub const WRAPS_DIR_NAME: &str = "wraps";
/// `.grain/vault-state.json` file name.
pub const VAULT_STATE_FILE_NAME: &str = "vault-state.json";

/// Maximum number of characters of an agent label slug (same bound as a field
/// key).
pub const MAX_AGENT_LABEL_CHARS: usize = 64;

pub fn rfc3339(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Parse an RFC 3339 timestamp from a control file (`E_INVALID` on bad values).
pub fn parse_rfc3339(field: &str, value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|parsed| parsed.with_timezone(&Utc))
        .map_err(|_| {
            GrainError::invalid_field(field, format!("{field} 必须是 RFC3339 时间"))
                .with_reason("invalid_timestamp")
        })
}

/// `secrets/.vault/` path.
pub fn vault_dir(data_dir: &DataDir) -> PathBuf {
    data_dir.secrets_dir().join(VAULT_DIR_NAME)
}

/// `secrets/.vault/meta.json` path.
pub fn meta_path(data_dir: &DataDir) -> PathBuf {
    vault_dir(data_dir).join(META_FILE_NAME)
}

/// `secrets/.vault/wraps/` path.
pub fn wraps_dir(data_dir: &DataDir) -> PathBuf {
    vault_dir(data_dir).join(WRAPS_DIR_NAME)
}

/// `secrets/.vault/wraps/<wrapId>.json` path.
pub fn wrap_path(data_dir: &DataDir, wrap_id: &str) -> PathBuf {
    wraps_dir(data_dir).join(format!("{wrap_id}.json"))
}

/// `.grain/vault-state.json` path.
pub fn vault_state_path(data_dir: &DataDir) -> PathBuf {
    data_dir.grain_dir().join(VAULT_STATE_FILE_NAME)
}

// ---------------------------------------------------------------------------
// KDF description (`§5.13`)
// ---------------------------------------------------------------------------

/// The `kdf` block of a wrap. The three v1 variants are `argon2id`, `raw` and
/// `hkdf-sha256`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "algo")]
pub enum KdfSpec {
    #[serde(rename = "argon2id")]
    Argon2id {
        m: u32,
        t: u32,
        p: u32,
        /// base64 of a 16 B salt.
        salt: String,
    },
    #[serde(rename = "raw")]
    Raw,
    #[serde(rename = "hkdf-sha256")]
    HkdfSha256 {
        /// base64 of a 16 B salt.
        salt: String,
        info: String,
    },
}

impl KdfSpec {
    /// Label used in errors and tests.
    pub fn algo(&self) -> &'static str {
        match self {
            KdfSpec::Argon2id { .. } => "argon2id",
            KdfSpec::Raw => "raw",
            KdfSpec::HkdfSha256 { .. } => "hkdf-sha256",
        }
    }

    /// Structural validation: the recorded salt must be exactly 16 B. Numeric
    /// limits are validated by [`super::kdf::validate_kdf_spec`] *before* any
    /// derivation.
    pub fn validate_structure(&self) -> Result<()> {
        match self {
            KdfSpec::Argon2id { salt, .. } => {
                decode_b64("kdf.salt", salt, SALT_BYTES)?;
            }
            KdfSpec::Raw => {}
            KdfSpec::HkdfSha256 { salt, .. } => {
                decode_b64("kdf.salt", salt, SALT_BYTES)?;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// meta.json
// ---------------------------------------------------------------------------

/// `secrets/.vault/meta.json` v1 (`§5.13`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetaV1 {
    pub v: u32,
    pub vault_id: String,
    pub created_at: String,
}

impl MetaV1 {
    pub fn new(vault_id: String, created_at: String) -> Self {
        Self {
            v: FORMAT_VERSION,
            vault_id,
            created_at,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.v != FORMAT_VERSION {
            return Err(GrainError::invalid_field(
                "v",
                format!("meta.json 版本 {} 非法", self.v),
            ));
        }
        if !is_hex(&self.vault_id, VAULT_ID_HEX) {
            return Err(GrainError::invalid_field(
                "vaultId",
                format!("vaultId 必须是 {VAULT_ID_HEX} 个十六进制字符"),
            ));
        }
        parse_rfc3339("createdAt", &self.created_at)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// wraps/<wrapId>.json and agent material
// ---------------------------------------------------------------------------

/// Credential type of a wrap (`§5.13`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WrapType {
    Password,
    Recovery,
    Keyfile,
    Agent,
}

impl WrapType {
    pub const fn as_str(self) -> &'static str {
        match self {
            WrapType::Password => "password",
            WrapType::Recovery => "recovery",
            WrapType::Keyfile => "keyfile",
            WrapType::Agent => "agent",
        }
    }

    /// The KDF variant each credential type is allowed to use in v1.
    pub fn accepts(self, kdf: &KdfSpec) -> bool {
        matches!(
            (self, kdf),
            (WrapType::Password, KdfSpec::Argon2id { .. })
                | (WrapType::Recovery | WrapType::Agent, KdfSpec::Raw)
                | (WrapType::Keyfile, KdfSpec::HkdfSha256 { .. })
        )
    }
}

/// `secrets/.vault/wraps/<wrapId>.json` v1 (`§5.13`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WrapV1 {
    pub v: u32,
    pub id: String,
    #[serde(rename = "type")]
    pub wrap_type: WrapType,
    pub kdf: KdfSpec,
    /// base64 of the 12 B AES-GCM nonce.
    pub nonce: String,
    /// base64 of the 16 B AES-GCM tag.
    pub tag: String,
    /// base64 of the wrapped DEK ciphertext (32 B).
    pub data: String,
    pub created_at: String,
}

impl WrapV1 {
    /// Build a wrap for `wrap_type`, generating a fresh random wrap id.
    pub fn new_sealed(
        wrap_type: WrapType,
        kdf: KdfSpec,
        wrapped: &crypto::WrappedDek,
        created_at: String,
    ) -> Self {
        Self {
            v: FORMAT_VERSION,
            id: random_hex(WRAP_ID_HEX / 2),
            wrap_type,
            kdf,
            nonce: encode_b64(&wrapped.nonce),
            tag: encode_b64(&wrapped.tag),
            data: encode_b64(&wrapped.data),
            created_at,
        }
    }

    /// Validate structure and the type/KDF pairing. Numeric KDF limits are
    /// checked separately before derivation (`super::kdf`).
    pub fn validate(&self) -> Result<()> {
        if self.v > FORMAT_VERSION {
            return Err(GrainError::unsupported(format!(
                "wrap 版本 {} 不受支持",
                self.v
            )));
        }
        if self.v != FORMAT_VERSION {
            return Err(GrainError::invalid_field(
                "v",
                format!("wrap 版本 {} 非法", self.v),
            ));
        }
        if !is_hex(&self.id, WRAP_ID_HEX) {
            return Err(GrainError::invalid_field(
                "id",
                format!("wrap id 必须是 {WRAP_ID_HEX} 个十六进制字符"),
            ));
        }
        if !self.wrap_type.accepts(&self.kdf) {
            return Err(GrainError::invalid_field(
                "kdf",
                format!(
                    "凭据类型 {} 与 KDF {} 不匹配",
                    self.wrap_type.as_str(),
                    self.kdf.algo()
                ),
            ));
        }
        self.kdf.validate_structure()?;
        decode_b64("nonce", &self.nonce, NONCE_BYTES)?;
        decode_b64("tag", &self.tag, TAG_BYTES)?;
        decode_b64("data", &self.data, KEY_BYTES)?;
        parse_rfc3339("createdAt", &self.created_at)?;
        Ok(())
    }

    /// Decode the wrapped-DEK parts after [`Self::validate`].
    pub fn wrapped_dek(&self) -> Result<crypto::WrappedDek> {
        self.validate()?;
        let mut nonce = [0u8; NONCE_BYTES];
        nonce.copy_from_slice(&decode_b64("nonce", &self.nonce, NONCE_BYTES)?);
        let data = decode_b64("data", &self.data, KEY_BYTES)?;
        let mut tag = [0u8; TAG_BYTES];
        tag.copy_from_slice(&decode_b64("tag", &self.tag, TAG_BYTES)?);
        Ok(crypto::WrappedDek { nonce, data, tag })
    }
}

/// Machine-level agent material v1: a wrap plus `label` and `fingerprint`
/// (`§5.13`; kept outside the data directory).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMaterialV1 {
    #[serde(flatten)]
    pub wrap: WrapV1,
    pub label: String,
    /// `sha256(authorization code)`, 64 hex characters.
    pub fingerprint: String,
}

impl AgentMaterialV1 {
    pub fn validate(&self) -> Result<()> {
        self.wrap.validate()?;
        if self.wrap.wrap_type != WrapType::Agent {
            return Err(GrainError::invalid_field(
                "type",
                "agent 材料的 type 必须是 agent",
            ));
        }
        validate_agent_label(&self.label)?;
        if !is_hex(&self.fingerprint, crypto::FINGERPRINT_HEX) {
            return Err(GrainError::invalid_field(
                "fingerprint",
                format!(
                    "fingerprint 必须是 {} 个十六进制字符",
                    crypto::FINGERPRINT_HEX
                ),
            ));
        }
        Ok(())
    }
}

/// Validate an agent label: an ASCII slug, 1-64 characters of
/// `[a-z0-9_-]`, starting with a letter or digit. Agent labels are also used as
/// throttle bucket keys, so the set is deliberately small and unambiguous.
pub fn validate_agent_label(label: &str) -> Result<()> {
    if label.is_empty() || label.chars().count() > MAX_AGENT_LABEL_CHARS {
        return Err(GrainError::invalid_field(
            "label",
            format!("label 必须是 1-{MAX_AGENT_LABEL_CHARS} 个字符"),
        ));
    }
    let mut chars = label.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => {
            return Err(
                GrainError::invalid_field("label", "label 必须以小写字母或数字开头")
                    .with_reason("invalid_label"),
            )
        }
    }
    if !chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-') {
        return Err(
            GrainError::invalid_field("label", "label 只能包含小写字母、数字、- 和 _")
                .with_reason("invalid_label"),
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// .grain/vault-state.json
// ---------------------------------------------------------------------------

/// `.grain/vault-state.json` v1 (`§5.11`). Unknown keys are preserved when the
/// file is rewritten (§5.12: "未知键保留").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultStateV1 {
    pub v: u32,
    pub lock_pending: bool,
    pub updated_at: String,
    /// Unknown keys preserved verbatim.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl VaultStateV1 {
    pub fn new(lock_pending: bool, updated_at: String) -> Self {
        Self {
            v: FORMAT_VERSION,
            lock_pending,
            updated_at,
            extra: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.v > FORMAT_VERSION {
            return Err(GrainError::unsupported(format!(
                "vault-state.json 版本 {} 不受支持",
                self.v
            )));
        }
        if self.v != FORMAT_VERSION {
            return Err(GrainError::invalid_field(
                "v",
                format!("vault-state.json 版本 {} 非法", self.v),
            ));
        }
        parse_rfc3339("updatedAt", &self.updated_at)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Low-level file IO
// ---------------------------------------------------------------------------

/// Parse a JSON control file value, mapping the failure classes of §5.13:
/// unparsable/truncated -> `E_IO`, `v > 1` -> `E_UNSUPPORTED`, missing/invalid
/// fields -> `E_INVALID`.
fn parse_control_value(value: Value, name: &str) -> Result<Value> {
    match value.get("v") {
        Some(Value::Number(number)) => {
            let Some(version) = number.as_u64() else {
                return Err(GrainError::invalid_field(
                    "v",
                    format!("{name} 的 v 必须是整数"),
                ));
            };
            if version > u64::from(FORMAT_VERSION) {
                return Err(GrainError::unsupported(format!(
                    "{name} 版本 {version} 不受支持；请升级 Grain"
                )));
            }
            if version == 0 {
                return Err(GrainError::invalid_field("v", format!("{name} 的 v 非法")));
            }
        }
        Some(_) => {
            return Err(GrainError::invalid_field(
                "v",
                format!("{name} 的 v 必须是整数"),
            ))
        }
        None => {
            return Err(GrainError::invalid_field(
                "v",
                format!("{name} 缺少必填字段 v"),
            ))
        }
    }
    Ok(value)
}

/// Read a JSON control file. Missing returns `Ok(None)`; read errors and
/// unparsable/truncated JSON return `E_IO` (`vault_control_corrupt`).
fn read_json_file(path: &Path) -> Result<Option<Value>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(GrainError::io_reason(
                "vault_control_read",
                format!("读取 {} 失败：{error}", path.display()),
            ))
        }
    };
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
        GrainError::io_reason(
            "vault_control_corrupt",
            format!("{} 损坏（JSON 解析失败），未做任何修改", path.display()),
        )
    })?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "vault 控制文件".to_string());
    Ok(Some(parse_control_value(value, &name)?))
}

/// Deserialize a validated control-file value, reporting missing/wrong fields
/// as `E_INVALID`.
fn deserialize_control<T: DeserializeOwned>(value: Value, name: &str) -> Result<T> {
    serde_json::from_value(value).map_err(|error| {
        GrainError::invalid(format!("{name} 字段缺失或类型非法：{error}"))
            .with_reason("control_field_invalid")
    })
}

/// Serialize a control file without a trailing newline (UTF-8, no BOM, no CR).
fn serialize_control<T: Serialize>(value: &T, name: &str) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|error| {
        GrainError::io_reason("vault_control_write", format!("{name} 序列化失败：{error}"))
    })
}

/// Atomically write a sensitive file and verify its private permissions
/// (Linux `0600`, Windows restricted DACL). Any failure is `E_IO`.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    platform::atomic_write(path, bytes)?;
    platform::set_private_perms(path, false)?;
    platform::verify_private(path, false)
}

/// Ensure a sensitive directory exists with private permissions (Linux `0700`,
/// Windows restricted DACL). Existing directories are repaired and re-verified;
/// a directory that cannot be confirmed private is `E_IO`.
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    if path.is_dir() {
        if platform::verify_private(path, true).is_ok() {
            return Ok(());
        }
        platform::reset_private_dacl(path, true)?;
        return platform::verify_private(path, true);
    }
    if path.exists() {
        return Err(GrainError::io_reason(
            "not_a_directory",
            format!("路径已存在但不是目录：{}", path.display()),
        ));
    }
    platform::ensure_private_dir(path)?;
    platform::verify_private(path, true)
}

/// Create the vault directory tree (`secrets/`, `secrets/.vault/`,
/// `secrets/.vault/wraps/`) with private permissions. This is a write-path
/// helper; read-only operations must never call it (`§4.6`, §5.1).
pub fn ensure_vault_dirs(data_dir: &DataDir) -> Result<()> {
    ensure_private_dir(&data_dir.secrets_dir())?;
    ensure_private_dir(&vault_dir(data_dir))?;
    ensure_private_dir(&wraps_dir(data_dir))
}

// ---------------------------------------------------------------------------
// Typed read/write helpers
// ---------------------------------------------------------------------------

/// Read `secrets/.vault/meta.json`. Missing means "no vault".
pub fn read_meta(data_dir: &DataDir) -> Result<Option<MetaV1>> {
    let Some(value) = read_json_file(&meta_path(data_dir))? else {
        return Ok(None);
    };
    let meta: MetaV1 = deserialize_control(value, META_FILE_NAME)?;
    meta.validate()?;
    Ok(Some(meta))
}

/// Write `meta.json` atomically. Callers must have checked that it does not
/// exist yet; this function only guards against an accidental overwrite of a
/// committed meta file.
pub fn write_meta(data_dir: &DataDir, meta: &MetaV1) -> Result<()> {
    meta.validate()?;
    let path = meta_path(data_dir);
    if path.exists() {
        return Err(
            GrainError::conflict("密码库已存在，拒绝覆盖 meta.json").with_reason("vault_exists")
        );
    }
    let bytes = serialize_control(meta, META_FILE_NAME)?;
    write_private_file(&path, &bytes)
}

/// Read every `wraps/<id>.json` in deterministic file-name order. A missing
/// wraps directory means "no wraps"; a corrupt wrap is `E_IO` (never silently
/// skipped: a committed wrap that cannot be parsed means the vault is damaged).
pub fn read_wraps(data_dir: &DataDir) -> Result<Vec<WrapV1>> {
    let dir = wraps_dir(data_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(GrainError::io_reason(
                "vault_control_read",
                format!("读取 wraps 目录失败 {}：{error}", dir.display()),
            ))
        }
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            GrainError::io_reason(
                "vault_control_read",
                format!("读取 wraps 目录失败 {}：{error}", dir.display()),
            )
        })?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        if !entry.path().is_file() {
            continue;
        }
        paths.push(entry.path());
    }
    paths.sort();
    let mut wraps = Vec::with_capacity(paths.len());
    for path in paths {
        wraps.push(read_wrap_file(&path)?);
    }
    Ok(wraps)
}

/// Read one wrap file and validate it (including that the embedded id matches
/// the file name).
pub fn read_wrap_file(path: &Path) -> Result<WrapV1> {
    let Some(value) = read_json_file(path)? else {
        return Err(GrainError::io_reason(
            "vault_control_read",
            format!("wrap 文件不存在：{}", path.display()),
        ));
    };
    let wrap: WrapV1 = deserialize_control(value, "wrap")?;
    wrap.validate()?;
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default();
    if wrap.id != stem {
        return Err(GrainError::invalid_field(
            "id",
            format!("wrap id 与文件名不一致：{}", path.display()),
        ));
    }
    Ok(wrap)
}

/// Atomically write one wrap file with private permissions.
pub fn write_wrap(data_dir: &DataDir, wrap: &WrapV1) -> Result<()> {
    wrap.validate()?;
    ensure_private_dir(&wraps_dir(data_dir))?;
    let path = wrap_path(data_dir, &wrap.id);
    let bytes = serialize_control(wrap, "wrap")?;
    write_private_file(&path, &bytes)
}

/// Delete one wrap file. Missing is not an error (idempotent cleanup).
pub fn delete_wrap(data_dir: &DataDir, wrap_id: &str) -> Result<()> {
    if !is_hex(wrap_id, WRAP_ID_HEX) {
        return Err(GrainError::invalid_field(
            "id",
            format!("wrap id 必须是 {WRAP_ID_HEX} 个十六进制字符"),
        ));
    }
    let path = wrap_path(data_dir, wrap_id);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(GrainError::io_reason(
            "vault_control_write",
            format!("删除 wrap 失败 {}：{error}", path.display()),
        )),
    }
}

/// Remove residual wraps left by a crashed `init` (no `meta.json` committed).
/// Only meaningful while the vault is not created; used by `init` so a retry
/// cannot resurrect a stale DEK.
pub fn clear_residual_wraps(data_dir: &DataDir) -> Result<()> {
    let dir = wraps_dir(data_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(GrainError::io_reason(
                "vault_control_write",
                format!("读取 wraps 目录失败 {}：{error}", dir.display()),
            ))
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| {
            GrainError::io_reason(
                "vault_control_write",
                format!("读取 wraps 目录失败 {}：{error}", dir.display()),
            )
        })?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        if path.is_file() {
            std::fs::remove_file(&path).map_err(|error| {
                GrainError::io_reason(
                    "vault_control_write",
                    format!("清理残留 wrap 失败 {}：{error}", path.display()),
                )
            })?;
        }
    }
    Ok(())
}

/// Read `.grain/vault-state.json`. Missing returns `Ok(None)`; corrupt files are
/// reported as errors and the caller must treat the vault as `lockPending`
/// (fail closed, `§6.6`).
pub fn read_vault_state(data_dir: &DataDir) -> Result<Option<VaultStateV1>> {
    let Some(value) = read_json_file(&vault_state_path(data_dir))? else {
        return Ok(None);
    };
    let state: VaultStateV1 = deserialize_control(value, VAULT_STATE_FILE_NAME)?;
    state.validate()?;
    Ok(Some(state))
}

/// Atomically write `.grain/vault-state.json` (preserving unknown keys from
/// `state.extra`). The `.grain/` directory is created with private permissions
/// if needed.
pub fn write_vault_state(data_dir: &DataDir, state: &VaultStateV1) -> Result<()> {
    state.validate()?;
    ensure_private_dir(&data_dir.grain_dir())?;
    let bytes = serialize_control(state, VAULT_STATE_FILE_NAME)?;
    write_private_file(&vault_state_path(data_dir), &bytes)
}

/// Read and validate a machine-level agent material file.
pub fn read_agent_material(path: &Path) -> Result<AgentMaterialV1> {
    let Some(value) = read_json_file(path)? else {
        return Err(GrainError::not_found(format!(
            "agent 材料不存在：{}",
            path.display()
        )));
    };
    let material: AgentMaterialV1 = deserialize_control(value, "agent 材料")?;
    material.validate()?;
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default();
    if material.wrap.id != stem {
        return Err(GrainError::invalid_field(
            "id",
            format!("agent 材料 id 与文件名不一致：{}", path.display()),
        ));
    }
    Ok(material)
}

/// Atomically write one agent material file with private permissions.
pub fn write_agent_material(dir: &Path, material: &AgentMaterialV1) -> Result<()> {
    material.validate()?;
    ensure_private_dir(dir)?;
    let path = dir.join(format!("{}.json", material.wrap.id));
    let bytes = serialize_control(material, "agent 材料")?;
    write_private_file(&path, &bytes)
}

// ---------------------------------------------------------------------------
// Keyfile (48 B binary)
// ---------------------------------------------------------------------------

/// A 48 B keyfile: 32 B HKDF input key + 16 B HKDF salt (`§5.13`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keyfile {
    pub key: [u8; KEY_BYTES],
    pub salt: [u8; SALT_BYTES],
}

impl Keyfile {
    /// Generate a fresh random keyfile.
    pub fn generate() -> Self {
        Self {
            key: crypto::random_array(),
            salt: crypto::random_array(),
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != KEYFILE_BYTES {
            return Err(GrainError::invalid_field(
                "keyfile",
                format!(
                    "keyfile 必须恰好 {KEYFILE_BYTES} 字节，实际 {} 字节",
                    bytes.len()
                ),
            )
            .with_reason("invalid_keyfile"));
        }
        let mut key = [0u8; KEY_BYTES];
        key.copy_from_slice(&bytes[..KEY_BYTES]);
        let mut salt = [0u8; SALT_BYTES];
        salt.copy_from_slice(&bytes[KEY_BYTES..]);
        Ok(Self { key, salt })
    }

    pub fn to_bytes(&self) -> [u8; KEYFILE_BYTES] {
        let mut out = [0u8; KEYFILE_BYTES];
        out[..KEY_BYTES].copy_from_slice(&self.key);
        out[KEY_BYTES..].copy_from_slice(&self.salt);
        out
    }
}

/// Read an existing keyfile. Wrong length is `E_INVALID`, unreadable is `E_IO`.
pub fn read_keyfile(path: &Path) -> Result<Keyfile> {
    let bytes = std::fs::read(path).map_err(|error| {
        GrainError::io_reason(
            "keyfile_read",
            format!("读取 keyfile 失败 {}：{error}", path.display()),
        )
    })?;
    Keyfile::from_bytes(&bytes)
}

/// Read the keyfile at `path`, or generate and write a new 48 B one when it
/// does not exist (`§6.6`: `vault init --keyfile <path>`). The generated file is
/// private (`0600`/restricted ACL) and verified after creation.
pub fn ensure_keyfile(path: &Path) -> Result<Keyfile> {
    if path.exists() {
        return read_keyfile(path);
    }
    let keyfile = Keyfile::generate();
    write_private_file(path, &keyfile.to_bytes())?;
    Ok(keyfile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    fn data_dir(dir: &tempfile::TempDir) -> DataDir {
        DataDir::resolve_with(Some(dir.path()), None, None).unwrap()
    }

    fn meta() -> MetaV1 {
        MetaV1::new("ab".repeat(16), "2026-12-06T10:00:00.000Z".to_string())
    }

    fn wrapped() -> crypto::WrappedDek {
        crypto::wrap_dek(&[7u8; KEY_BYTES], &[9u8; KEY_BYTES]).unwrap()
    }

    fn password_wrap() -> WrapV1 {
        WrapV1::new_sealed(
            WrapType::Password,
            KdfSpec::Argon2id {
                m: 65_536,
                t: 3,
                p: 1,
                salt: encode_b64(&[3u8; SALT_BYTES]),
            },
            &wrapped(),
            "2026-12-06T10:00:00.000Z".to_string(),
        )
    }

    fn write_raw(path: impl AsRef<Path>, text: &str) {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn meta_round_trips_and_unknown_fields_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        assert!(read_meta(&data).unwrap().is_none());
        ensure_vault_dirs(&data).unwrap();
        write_meta(&data, &meta()).unwrap();
        let read = read_meta(&data).unwrap().unwrap();
        assert_eq!(read, meta());
        // Unknown field is ignored by the reader (`§5.13`).
        let value = serde_json::json!({
            "v": 1,
            "vaultId": "ab".repeat(16),
            "createdAt": "2026-12-06T10:00:00.000Z",
            "futureField": {"x": 1}
        });
        write_raw(meta_path(&data), &serde_json::to_string(&value).unwrap());
        let read = read_meta(&data).unwrap().unwrap();
        assert_eq!(read.vault_id, "ab".repeat(16));
    }

    #[test]
    fn meta_write_never_overwrites_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        ensure_vault_dirs(&data).unwrap();
        let first = meta();
        write_meta(&data, &first).unwrap();
        let before = std::fs::read(meta_path(&data)).unwrap();
        let error = write_meta(&data, &first).unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
        assert_eq!(std::fs::read(meta_path(&data)).unwrap(), before);
    }

    #[test]
    fn unsupported_version_is_e_unsupported_and_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        ensure_vault_dirs(&data).unwrap();
        write_raw(
            meta_path(&data),
            r#"{"v":2,"vaultId":"abababababababababababababababab","createdAt":"2026-12-06T10:00:00.000Z"}"#,
        );
        let before = std::fs::read(meta_path(&data)).unwrap();
        let error = read_meta(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert_eq!(std::fs::read(meta_path(&data)).unwrap(), before);
    }

    #[test]
    fn truncated_file_is_e_io_while_type_errors_are_e_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        ensure_vault_dirs(&data).unwrap();
        // Truncated JSON -> E_IO.
        write_raw(meta_path(&data), r#"{"v":1,"vaultId":"#);
        let error = read_meta(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("vault_control_corrupt"));
        // Wrong field type -> E_INVALID.
        write_raw(
            meta_path(&data),
            r#"{"v":1,"vaultId":42,"createdAt":"2026-12-06T10:00:00.000Z"}"#,
        );
        let error = read_meta(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        // Missing required field -> E_INVALID.
        write_raw(
            meta_path(&data),
            r#"{"v":1,"vaultId":"abababababababababababababababab"}"#,
        );
        let error = read_meta(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        // Invalid vaultId length -> E_INVALID.
        write_raw(
            meta_path(&data),
            r#"{"v":1,"vaultId":"abc","createdAt":"2026-12-06T10:00:00.000Z"}"#,
        );
        let error = read_meta(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
    }

    #[test]
    fn wrap_round_trips_and_checks_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        ensure_vault_dirs(&data).unwrap();
        let wrap = password_wrap();
        let expected = wrap.wrapped_dek().unwrap();
        write_wrap(&data, &wrap).unwrap();
        let wraps = read_wraps(&data).unwrap();
        assert_eq!(wraps, vec![wrap.clone()]);
        assert_eq!(wraps[0].wrapped_dek().unwrap(), expected);
        // Temp files and non-JSON files are ignored.
        write_raw(wraps_dir(&data).join(".stale.tmp"), "x");
        write_raw(wraps_dir(&data).join("notes.txt"), "x");
        assert_eq!(read_wraps(&data).unwrap().len(), 1);
        // A wrap whose embedded id differs from the file name is invalid.
        let other = WrapV1 {
            id: "00".repeat(WRAP_ID_HEX / 2),
            ..password_wrap()
        };
        let other_path = wrap_path(&data, &"11".repeat(WRAP_ID_HEX / 2));
        write_raw(&other_path, &serde_json::to_string(&other).unwrap());
        let error = read_wraps(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
    }

    #[test]
    fn wrap_type_and_kdf_must_match() {
        let wrap = WrapV1 {
            kdf: KdfSpec::Raw,
            ..password_wrap()
        };
        let error = wrap.validate().unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        let mut material = AgentMaterialV1 {
            wrap: WrapV1 {
                wrap_type: WrapType::Agent,
                kdf: KdfSpec::Raw,
                ..password_wrap()
            },
            label: "ci".to_string(),
            fingerprint: "ab".repeat(32),
        };
        assert!(material.validate().is_ok());
        material.label = "Bad Label".to_string();
        assert_eq!(material.validate().unwrap_err().code, ErrorCode::Invalid);
        material.label = "ok".to_string();
        material.fingerprint = "zz".repeat(32);
        assert_eq!(material.validate().unwrap_err().code, ErrorCode::Invalid);
    }

    #[test]
    fn wrap_unknown_fields_are_ignored_and_corruption_is_classified() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        ensure_vault_dirs(&data).unwrap();
        let mut value = serde_json::to_value(password_wrap()).unwrap();
        value["futureOption"] = serde_json::json!(true);
        write_raw(
            wrap_path(&data, value["id"].as_str().unwrap()),
            &serde_json::to_string(&value).unwrap(),
        );
        assert_eq!(read_wraps(&data).unwrap().len(), 1);

        // nonce as a number is a type error (E_INVALID), truncation is E_IO.
        let id = value["id"].as_str().unwrap().to_string();
        let mut broken = value.clone();
        broken["nonce"] = serde_json::json!(12);
        write_raw(
            wrap_path(&data, &id),
            &serde_json::to_string(&broken).unwrap(),
        );
        assert_eq!(read_wraps(&data).unwrap_err().code, ErrorCode::Invalid);

        write_raw(wrap_path(&data, &id), r#"{"v":1,"id":"#);
        let error = read_wraps(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("vault_control_corrupt"));

        // A base64 field with a wrong decoded length is E_INVALID.
        let mut short = value.clone();
        short["nonce"] = serde_json::json!(encode_b64(&[1u8; 8]));
        write_raw(
            wrap_path(&data, &id),
            &serde_json::to_string(&short).unwrap(),
        );
        assert_eq!(read_wraps(&data).unwrap_err().code, ErrorCode::Invalid);
    }

    #[test]
    fn residual_wraps_are_cleared_only_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        ensure_vault_dirs(&data).unwrap();
        let wrap = password_wrap();
        write_wrap(&data, &wrap).unwrap();
        assert_eq!(read_wraps(&data).unwrap().len(), 1);
        clear_residual_wraps(&data).unwrap();
        assert!(read_wraps(&data).unwrap().is_empty());
        assert!(!wrap_path(&data, &wrap.id).exists());
        // Idempotent when the directory does not exist.
        let missing = tempfile::tempdir().unwrap();
        let missing_data = data_dir(&missing);
        clear_residual_wraps(&missing_data).unwrap();
    }

    #[test]
    fn vault_state_round_trips_and_preserves_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        assert!(read_vault_state(&data).unwrap().is_none());
        let mut state = VaultStateV1::new(true, "2026-12-06T10:00:00.000Z".to_string());
        state
            .extra
            .insert("futureKey".to_string(), serde_json::json!({"a": 1}));
        write_vault_state(&data, &state).unwrap();
        let text = std::fs::read_to_string(vault_state_path(&data)).unwrap();
        assert!(text.contains("futureKey"));
        assert!(text.contains("\"lockPending\":true"));
        let read = read_vault_state(&data).unwrap().unwrap();
        assert!(read.lock_pending);
        assert_eq!(
            read.extra.get("futureKey"),
            Some(&serde_json::json!({"a": 1}))
        );
    }

    #[test]
    fn vault_state_corruption_is_classified() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        ensure_private_dir(&data.grain_dir()).unwrap();
        write_raw(vault_state_path(&data), "not json");
        let error = read_vault_state(&data).unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        write_raw(
            vault_state_path(&data),
            r#"{"v":1,"lockPending":"yes","updatedAt":"2026-12-06T10:00:00.000Z"}"#,
        );
        assert_eq!(
            read_vault_state(&data).unwrap_err().code,
            ErrorCode::Invalid
        );
        write_raw(
            vault_state_path(&data),
            r#"{"v":3,"lockPending":true,"updatedAt":"2026-12-06T10:00:00.000Z"}"#,
        );
        assert_eq!(
            read_vault_state(&data).unwrap_err().code,
            ErrorCode::Unsupported
        );
    }

    #[test]
    fn keyfile_is_generated_once_with_the_expected_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grain.key");
        assert!(!path.exists());
        let generated = ensure_keyfile(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), KEYFILE_BYTES);
        assert_eq!(bytes.len(), 48);
        // A second call reads the same keyfile unchanged.
        let again = ensure_keyfile(&path).unwrap();
        assert_eq!(generated, again);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        // Wrong length is E_INVALID.
        std::fs::write(&path, [0u8; 47]).unwrap();
        assert_eq!(read_keyfile(&path).unwrap_err().code, ErrorCode::Invalid);
        // Missing file is E_IO for a pure read.
        assert_eq!(
            read_keyfile(&dir.path().join("nope.key")).unwrap_err().code,
            ErrorCode::Io
        );
        assert!(!dir.path().join("nope.key").exists());
    }

    #[test]
    fn atomic_write_leaves_no_temp_files_behind() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        ensure_vault_dirs(&data).unwrap();
        write_meta(&data, &meta()).unwrap();
        let mut entries: Vec<String> = std::fs::read_dir(vault_dir(&data))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![META_FILE_NAME.to_string(), WRAPS_DIR_NAME.to_string()]
        );
        assert!(entries.iter().all(|name| !name.contains(".tmp")));
    }
}
