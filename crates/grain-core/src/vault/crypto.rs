//! Cryptographic primitives for the password vault (`docs/architecture.md`
//! §5.3, §8.2).
//!
//! This module is deliberately a *primitive* layer: it never touches the
//! filesystem, never decides where a key comes from and never exposes plaintext
//! through an error. The key hierarchy is:
//!
//! ```text
//! DEK  = 32 random bytes
//! KEK  = argon2id(password) | raw(recovery/agent code) | HKDF-SHA256(keyfile)
//! wrap = AES-256-GCM(KEK, 12 B nonce) over the DEK, 16 B tag stored separately
//! entry = AES-256-GCM(DEK, 12 B nonce, AAD = main:v1:<vaultId>:<normalized path>)
//! ```
//!
//! Entry AAD binds the ciphertext to the vault and to the canonical relative
//! path, so renaming/moving an entry *requires* decrypt-then-re-encrypt; copying
//! a ciphertext block to another path is detected as an integrity failure.
//! Decryption errors never include the key or the plaintext (`§5.3`, §8.7).

use std::collections::HashSet;
use std::path::Path;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use crate::error::{ErrorContext, GrainError, Result};

/// Domain separation prefix for entry AAD (`§5.3`).
pub const AAD_DOMAIN: &str = "main:v1";
/// DEK / KEK / keyfile key length.
pub const KEY_BYTES: usize = 32;
/// AES-256-GCM nonce length.
pub const NONCE_BYTES: usize = 12;
/// AES-256-GCM tag length.
pub const TAG_BYTES: usize = 16;
/// Salt length for argon2id and HKDF keyfile derivation.
pub const SALT_BYTES: usize = 16;
/// Length of a keyfile: 32 B key followed by 16 B salt.
pub const KEYFILE_BYTES: usize = KEY_BYTES + SALT_BYTES;
/// Length of a recovery code / agent authorization code.
pub const RECOVERY_BYTES: usize = 32;
/// `vaultId` is 16 random bytes rendered as 32 hexadecimal characters.
pub const VAULT_ID_HEX: usize = 32;
/// Wrap id is 8 random bytes rendered as 16 hexadecimal characters.
pub const WRAP_ID_HEX: usize = 16;
/// `sha256(agent authorization code)` rendered as 64 hexadecimal characters.
pub const FINGERPRINT_HEX: usize = 64;
/// `dataDirKey = sha256(real data dir)[..16]` rendered as 32 hexadecimal
/// characters.
pub const DATA_DIR_KEY_HEX: usize = 32;

/// Current entry block / payload version (`§5.12`).
pub const SECRET_FORMAT_VERSION: u32 = 1;

/// Maximum serialized payload size (`§5.3`: whole payload <= 16 KiB).
pub const MAX_PAYLOAD_BYTES: usize = 16 * 1024;
/// Maximum size of one field value (`§5.3`: each field <= 8 KiB).
pub const MAX_FIELD_VALUE_BYTES: usize = 8 * 1024;
/// Maximum number of characters of a field key (`^[a-z][a-z0-9_-]{0,63}$`).
pub const MAX_FIELD_KEY_CHARS: usize = 64;

/// Fenced code block language tag used inside `secrets/<slug>.md`.
pub const SECRET_BLOCK_FENCE: &str = "grain-secret";

/// Build a `GrainError` carrying both a `field` and a `reason` in
/// `data.context` (the shared `with_context` replaces the whole context, so the
/// two helpers cannot be chained).
pub(crate) fn invalid_context(
    field: &str,
    message: impl Into<String>,
    reason: Option<&str>,
) -> GrainError {
    GrainError::new(crate::error::ErrorCode::Invalid, message).with_context(ErrorContext {
        field: Some(field.to_string()),
        reason: reason.map(str::to_string),
        ..Default::default()
    })
}

/// Fill `bytes.len()` cryptographically secure random bytes (`OsRng`).
pub fn random_bytes(bytes: &mut [u8]) {
    rand::rngs::OsRng.fill_bytes(bytes);
}

/// Random byte array of compile-time-known length.
pub fn random_array<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    random_bytes(&mut out);
    out
}

/// Random bytes rendered as lowercase hexadecimal.
pub fn random_hex(byte_len: usize) -> String {
    let mut bytes = vec![0u8; byte_len];
    random_bytes(&mut bytes);
    hex::encode(bytes)
}

/// SHA-256 digest rendered as lowercase hexadecimal.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Render a hex string in hyphen-separated groups (e.g. a recovery code as
/// `8×8` characters). Input shorter than `group_len` is returned unchanged.
pub fn format_grouped_hex(value: &str, group_len: usize) -> String {
    if group_len == 0 || value.len() <= group_len {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + value.len() / group_len);
    for (index, chunk) in value.as_bytes().chunks(group_len).enumerate() {
        if index > 0 {
            out.push('-');
        }
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
    }
    out
}

/// Normalize a user-supplied recovery code / authorization code: remove
/// hyphens and all whitespace and lowercase the remaining characters
/// (`§5.13`: "输入忽略连字符/空白/大小写").
pub fn normalize_hex_input(input: &str) -> String {
    input
        .chars()
        .filter(|ch| *ch != '-' && !ch.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Parse a grouped recovery/authorization code into its raw bytes; `None` when
/// the normalized form is not exactly `expected_hex_len` hex characters.
pub fn parse_hex_code(input: &str, expected_hex_len: usize) -> Option<Vec<u8>> {
    let normalized = normalize_hex_input(input);
    if !is_hex(&normalized, expected_hex_len) {
        return None;
    }
    hex::decode(normalized).ok()
}

/// True when `value` is exactly `len` ASCII hexadecimal characters.
pub(crate) fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Validate a `vaultId` (`32` hexadecimal characters).
pub fn validate_vault_id(vault_id: &str, field: &str) -> Result<()> {
    if !is_hex(vault_id, VAULT_ID_HEX) {
        return Err(invalid_context(
            field,
            format!("{field} 必须是 {VAULT_ID_HEX} 个十六进制字符"),
            None,
        ));
    }
    Ok(())
}

/// Validate a wrap/material id (`16` hexadecimal characters).
pub fn validate_wrap_id(wrap_id: &str, field: &str) -> Result<()> {
    if !is_hex(wrap_id, WRAP_ID_HEX) {
        return Err(invalid_context(
            field,
            format!("{field} 必须是 {WRAP_ID_HEX} 个十六进制字符"),
            None,
        ));
    }
    Ok(())
}

/// Base64-encode bytes (standard alphabet, with padding).
pub(crate) fn encode_b64(bytes: &[u8]) -> String {
    BASE64.encode(bytes)
}

/// Decode a base64 field and require an exact decoded length.
pub(crate) fn decode_b64(field: &str, value: &str, expected_len: usize) -> Result<Vec<u8>> {
    let bytes = BASE64.decode(value).map_err(|_| {
        invalid_context(
            field,
            format!("{field} 不是合法的 base64 编码"),
            Some("invalid_base64"),
        )
    })?;
    if bytes.len() != expected_len {
        return Err(invalid_context(
            field,
            format!(
                "{field} 解码后必须为 {expected_len} 字节，实际 {} 字节",
                bytes.len()
            ),
            None,
        ));
    }
    Ok(bytes)
}

/// Decode a variable-length base64 field (entry ciphertext) and require it to
/// be non-empty.
pub(crate) fn decode_b64_variable(field: &str, value: &str) -> Result<Vec<u8>> {
    let bytes = BASE64.decode(value).map_err(|_| {
        invalid_context(
            field,
            format!("{field} 不是合法的 base64 编码"),
            Some("invalid_base64"),
        )
    })?;
    if bytes.is_empty() {
        return Err(invalid_context(
            field,
            format!("{field} 不能为空"),
            Some("empty_ciphertext"),
        ));
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Entry path normalization and containment
// ---------------------------------------------------------------------------

/// Normalize a secret-entry relative path and enforce the `secrets/*.md` scope.
///
/// Reuses [`crate::notes::normalize_path`] (backslash conversion, NFC, removal
/// of `.`/empty segments, rejection of absolute paths/`..`/NUL/control chars)
/// and then requires exactly one top-level file under `secrets/`:
///
/// * `/` separated, NFC, original case, no `./` (all from `normalize_path`);
/// * no nested directories (`secrets/<name>.md` only);
/// * Windows-unsafe names/characters are rejected so a path that is written on
///   one platform cannot become an unaddressable file on the other.
pub fn normalize_entry_path(relative: &str) -> Result<String> {
    let normalized = crate::notes::normalize_path(relative)?;
    let mut parts = normalized.split('/');
    let domain = parts.next().unwrap_or_default();
    let file = parts.next();
    if domain != crate::constants::SECRETS_DIR_NAME || parts.next().is_some() {
        return Err(invalid_context(
            "path",
            "密码条目路径必须位于 secrets/ 下且只能有一层（secrets/<name>.md）",
            Some("outside_secrets"),
        ));
    }
    let Some(file) = file else {
        return Err(invalid_context(
            "path",
            "密码条目路径必须位于 secrets/ 下",
            Some("outside_secrets"),
        ));
    };
    if file == ".md" || !file.ends_with(".md") {
        return Err(invalid_context("path", "密码条目文件必须以 .md 结尾", None));
    }
    let stem = &file[..file.len() - 3];
    if stem.is_empty() {
        return Err(invalid_context("path", "密码条目文件名不能为空", None));
    }
    if file.ends_with('.') || file.ends_with(' ') {
        return Err(invalid_context(
            "path",
            "密码条目文件名不能以点或空格结尾",
            Some("trailing_dot_or_space"),
        ));
    }
    for ch in file.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
            return Err(invalid_context(
                "path",
                format!("密码条目文件名包含非法字符 {ch:?}"),
                Some("invalid_path_char"),
            ));
        }
        if ch.is_control() {
            return Err(invalid_context(
                "path",
                "密码条目文件名不能包含控制字符",
                None,
            ));
        }
    }
    if crate::notes::is_windows_reserved_name(file) {
        return Err(invalid_context(
            "path",
            "密码条目文件名是 Windows 保留名",
            Some("reserved_name"),
        ));
    }
    Ok(normalized)
}

/// NFC aura for AAD: normalize a path that has already been validated.
fn aad_path(normalized: &str) -> String {
    normalized.nfc().collect()
}

/// Verify that `normalized_path` cannot escape `root` through symbolic links.
///
/// The nearest existing ancestor is canonicalized and must stay under the
/// canonical root; missing trailing components are appended lexically (they
/// cannot be symlinks yet). A missing/unresolvable root is `E_IO`.
pub fn verify_entry_containment(root: &Path, normalized_path: &str) -> Result<()> {
    let root_real = root.canonicalize().map_err(|error| {
        GrainError::io_reason(
            "data_dir_unavailable",
            format!("无法解析数据目录真实路径 {}：{error}", root.display()),
        )
    })?;
    let target = root.join(normalized_path);
    let mut existing = target.as_path();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return Err(invalid_context(
                "path",
                "密码条目路径越界",
                Some("symlink_escape"),
            ));
        };
        missing.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            return Err(invalid_context(
                "path",
                "密码条目路径越界",
                Some("symlink_escape"),
            ));
        };
        existing = parent;
    }
    let mut resolved = existing.canonicalize().map_err(|error| {
        GrainError::io_reason(
            "containment_check",
            format!("无法解析密码条目父目录 {}：{error}", existing.display()),
        )
    })?;
    for name in missing.iter().rev() {
        resolved.push(name);
    }
    if !resolved.starts_with(&root_real) {
        return Err(invalid_context(
            "path",
            "密码条目路径越出数据目录（符号链接逃逸）",
            Some("symlink_escape"),
        ));
    }
    Ok(())
}

/// Build the entry AAD `main:v1:<vaultId>:<normalized path>` (`§5.3`).
pub fn entry_aad(vault_id: &str, normalized_path: &str) -> Result<Vec<u8>> {
    validate_vault_id(vault_id, "vaultId")?;
    let normalized = normalize_entry_path(normalized_path)?;
    Ok(format!("{AAD_DOMAIN}:{vault_id}:{}", aad_path(&normalized)).into_bytes())
}

// ---------------------------------------------------------------------------
// Key wrapping (KEK -> DEK)
// ---------------------------------------------------------------------------

/// Result of wrapping the DEK with a KEK. The GCM tag is stored separately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedDek {
    pub nonce: [u8; NONCE_BYTES],
    /// Ciphertext without the tag.
    pub data: Vec<u8>,
    pub tag: [u8; TAG_BYTES],
}

/// AES-256-GCM encrypt with a fresh nonce; returns ciphertext and detached tag.
fn seal_with_key(
    key: &[u8; KEY_BYTES],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<([u8; NONCE_BYTES], Vec<u8>, [u8; TAG_BYTES])> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| GrainError::io_reason("crypto_key", "AES-256-GCM 密钥长度非法（内部错误）"))?;
    let nonce_bytes: [u8; NONCE_BYTES] = random_array();
    let mut ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| GrainError::io_reason("secret_integrity", "加密失败（内部错误）"))?;
    if ciphertext.len() < TAG_BYTES {
        return Err(GrainError::io_reason(
            "secret_integrity",
            "加密结果缺少认证标签（内部错误）",
        ));
    }
    let tag_bytes = ciphertext.split_off(ciphertext.len() - TAG_BYTES);
    let mut tag = [0u8; TAG_BYTES];
    tag.copy_from_slice(&tag_bytes);
    Ok((nonce_bytes, ciphertext, tag))
}

/// AES-256-GCM decrypt with a detached tag; `None` means authentication failed.
fn open_with_key(
    key: &[u8; KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    data: &[u8],
    tag: &[u8; TAG_BYTES],
    aad: &[u8],
) -> Option<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let mut ciphertext = Vec::with_capacity(data.len() + TAG_BYTES);
    ciphertext.extend_from_slice(data);
    ciphertext.extend_from_slice(tag);
    cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: &ciphertext,
                aad,
            },
        )
        .ok()
}

/// Wrap the 32 B DEK with a 32 B KEK (`§8.2`).
pub fn wrap_dek(kek: &[u8; KEY_BYTES], dek: &[u8; KEY_BYTES]) -> Result<WrappedDek> {
    let (nonce, data, tag) = seal_with_key(kek, dek, &[])?;
    Ok(WrappedDek { nonce, data, tag })
}

/// Unwrap the DEK. A wrong KEK or a tampered wrap is `E_AUTH` (the caller must
/// not distinguish "wrong credential" from "corrupt wrap" when unlocking).
pub fn unwrap_dek(
    kek: &[u8; KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    data: &[u8],
    tag: &[u8; TAG_BYTES],
) -> Result<Zeroizing<[u8; KEY_BYTES]>> {
    let plaintext = open_with_key(kek, nonce, data, tag, &[]).ok_or_else(|| {
        GrainError::auth("凭据无效，无法解开密码库").with_reason("credential_mismatch")
    })?;
    if plaintext.len() != KEY_BYTES {
        return Err(GrainError::auth("凭据无效，无法解开密码库").with_reason("credential_mismatch"));
    }
    let mut dek = Zeroizing::new([0u8; KEY_BYTES]);
    dek.copy_from_slice(&plaintext);
    Ok(dek)
}

// ---------------------------------------------------------------------------
// Entry payload v1 (`§5.3`)
// ---------------------------------------------------------------------------

/// One ordered field of a secret payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretField {
    pub key: String,
    pub value: String,
}

impl SecretField {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
        }
    }
}

/// Plaintext payload v1: `{"v":1,"fields":[{"key":...,"value":...}]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretPayload {
    pub v: u32,
    pub fields: Vec<SecretField>,
}

impl SecretPayload {
    /// Build a v1 payload from ordered fields.
    pub fn new(fields: Vec<SecretField>) -> Self {
        Self {
            v: SECRET_FORMAT_VERSION,
            fields,
        }
    }

    /// Validate the payload contract: version, ordered non-empty fields, key
    /// pattern, key uniqueness, per-value and whole-payload size limits.
    ///
    /// `v > 1` is `E_UNSUPPORTED`; everything else is `E_INVALID` and must not
    /// write an entry.
    pub fn validate(&self) -> Result<()> {
        if self.v > SECRET_FORMAT_VERSION {
            return Err(GrainError::unsupported(format!(
                "密码条目载荷版本 {} 不受支持",
                self.v
            )));
        }
        if self.v != SECRET_FORMAT_VERSION {
            return Err(invalid_context(
                "v",
                format!("密码条目载荷版本 {} 非法", self.v),
                None,
            ));
        }
        if self.fields.is_empty() {
            return Err(invalid_context("fields", "密码条目至少需要 1 个字段", None));
        }
        let mut keys: HashSet<&str> = HashSet::with_capacity(self.fields.len());
        for field in &self.fields {
            if field.key.chars().count() > MAX_FIELD_KEY_CHARS || !valid_field_key(&field.key) {
                return Err(invalid_context(
                    "fields",
                    format!(
                        "字段 key 必须匹配 ^[a-z][a-z0-9_-]{{0,63}}$，实际非法：{}",
                        crate::notes::fold_case(&field.key)
                    ),
                    Some("invalid_field_key"),
                ));
            }
            if !keys.insert(field.key.as_str()) {
                return Err(invalid_context(
                    "fields",
                    format!("字段 key 重复：{}", field.key),
                    Some("duplicate_field_key"),
                ));
            }
            if field.value.len() > MAX_FIELD_VALUE_BYTES {
                return Err(invalid_context(
                    "fields",
                    format!(
                        "字段 {} 的值最多 {MAX_FIELD_VALUE_BYTES} 字节，实际 {} 字节",
                        field.key,
                        field.value.len()
                    ),
                    Some("size_limit"),
                ));
            }
        }
        let serialized = serde_json::to_vec(self)
            .map_err(|error| GrainError::io_reason("secret_payload", error.to_string()))?;
        if serialized.len() > MAX_PAYLOAD_BYTES {
            return Err(invalid_context(
                "payload",
                format!(
                    "密码条目载荷最多 {MAX_PAYLOAD_BYTES} 字节，实际 {} 字节",
                    serialized.len()
                ),
                Some("size_limit"),
            ));
        }
        Ok(())
    }

    /// Validate and serialize to the on-disk plaintext JSON.
    pub fn to_json_vec(&self) -> Result<Vec<u8>> {
        self.validate()?;
        serde_json::to_vec(self)
            .map_err(|error| GrainError::io_reason("secret_payload", error.to_string()))
    }

    /// Parse and validate a decrypted payload. Malformed JSON is an integrity
    /// failure (`E_IO`); schema violations are `E_INVALID`; a future payload
    /// version is `E_UNSUPPORTED`.
    pub fn from_plaintext(bytes: &[u8]) -> Result<Self> {
        let payload: Self = serde_json::from_slice(bytes)
            .map_err(|_| GrainError::io_reason("secret_integrity", "密码条目载荷损坏，无法解析"))?;
        payload.validate()?;
        Ok(payload)
    }
}

/// `^[a-z][a-z0-9_-]{0,63}$` without a regex dependency.
fn valid_field_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

// ---------------------------------------------------------------------------
// Secret block (AES-256-GCM over the payload, AAD-bound to vault + path)
// ---------------------------------------------------------------------------

/// A decrypted-but-unparsed secret block: the ciphertext, its nonce and its
/// detached tag. `v`/`vault` are the metadata stored next to it in the entry
/// file (`§5.3`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretBlock {
    pub v: u32,
    pub vault: String,
    pub nonce: [u8; NONCE_BYTES],
    pub data: Vec<u8>,
    pub tag: [u8; TAG_BYTES],
}

impl SecretBlock {
    /// Build a block from already-decoded parts (no validation).
    pub fn new(
        v: u32,
        vault: String,
        nonce: [u8; NONCE_BYTES],
        data: Vec<u8>,
        tag: [u8; TAG_BYTES],
    ) -> Self {
        Self {
            v,
            vault,
            nonce,
            data,
            tag,
        }
    }

    /// Validate metadata and the detached-tag base64 fields.
    pub fn validate_metadata(&self) -> Result<()> {
        if self.v > SECRET_FORMAT_VERSION {
            return Err(GrainError::unsupported(format!(
                "密码条目密文块版本 {} 不受支持",
                self.v
            )));
        }
        if self.v != SECRET_FORMAT_VERSION {
            return Err(invalid_context("v", "密码条目密文块版本非法", None));
        }
        validate_vault_id(&self.vault, "vault")?;
        Ok(())
    }
}

/// Encrypt a validated payload for `rel_path`. The path is normalized before it
/// becomes part of the AAD, so the same logical path always yields the same AAD
/// on Windows and Linux.
pub fn seal_entry(
    dek: &[u8; KEY_BYTES],
    vault_id: &str,
    rel_path: &str,
    payload: &SecretPayload,
) -> Result<SecretBlock> {
    payload.validate()?;
    let normalized = normalize_entry_path(rel_path)?;
    validate_vault_id(vault_id, "vaultId")?;
    let aad = entry_aad(vault_id, &normalized)?;
    let plaintext = payload.to_json_vec()?;
    let (nonce, data, tag) = seal_with_key(dek, &plaintext, &aad)?;
    Ok(SecretBlock {
        v: SECRET_FORMAT_VERSION,
        vault: vault_id.to_string(),
        nonce,
        data,
        tag,
    })
}

/// Decrypt and validate a payload for `rel_path`.
///
/// A block version above v1 is `E_UNSUPPORTED`; a vault mismatch or an
/// AAD/tag mismatch is `E_IO` with `context.reason = secret_integrity` and no
/// plaintext is returned.
pub fn open_entry(
    dek: &[u8; KEY_BYTES],
    vault_id: &str,
    rel_path: &str,
    block: &SecretBlock,
) -> Result<SecretPayload> {
    if block.v > SECRET_FORMAT_VERSION {
        return Err(GrainError::unsupported(format!(
            "密码条目密文块版本 {} 不受支持",
            block.v
        )));
    }
    if block.v != SECRET_FORMAT_VERSION {
        return Err(invalid_context("v", "密码条目密文块版本非法", None));
    }
    validate_vault_id(vault_id, "vaultId")?;
    if block.vault != vault_id {
        return Err(GrainError::io_reason(
            "secret_integrity",
            "密码条目属于其他密码库，密文校验失败",
        ));
    }
    let normalized = normalize_entry_path(rel_path)?;
    let aad = entry_aad(vault_id, &normalized)?;
    let plaintext =
        open_with_key(dek, &block.nonce, &block.data, &block.tag, &aad).ok_or_else(|| {
            GrainError::io_reason(
                "secret_integrity",
                "密码条目密文校验失败（vaultId 或路径不匹配）",
            )
        })?;
    SecretPayload::from_plaintext(&plaintext)
}

/// Decrypt under the old path and re-encrypt under the new path.
///
/// This is the *only* supported way to rename/move an entry: the AAD binds the
/// ciphertext to its path, so copying ciphertext is forbidden (`§5.3`).
pub fn reseal_entry(
    dek: &[u8; KEY_BYTES],
    vault_id: &str,
    old_path: &str,
    new_path: &str,
    block: &SecretBlock,
) -> Result<SecretBlock> {
    let payload = open_entry(dek, vault_id, old_path, block)?;
    seal_entry(dek, vault_id, new_path, &payload)
}

// ---------------------------------------------------------------------------
// Entry-file block encoding (YAML inside a ```grain-secret fence)
// ---------------------------------------------------------------------------

/// The on-disk form of a [`SecretBlock`]: base64 strings inside the fenced
/// YAML block of a password entry. Kept separate from [`SecretBlock`] so the
/// plaintext/decoded form never leaks into JSON output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodedSecretBlock {
    pub v: u32,
    pub vault: String,
    pub nonce: String,
    pub data: String,
    pub tag: String,
}

impl EncodedSecretBlock {
    /// Encode a block for storage inside the entry-file fence.
    pub fn from_block(block: &SecretBlock) -> Self {
        Self {
            v: block.v,
            vault: block.vault.clone(),
            nonce: encode_b64(&block.nonce),
            data: encode_b64(&block.data),
            tag: encode_b64(&block.tag),
        }
    }

    /// Decode back into a [`SecretBlock`], validating base64 lengths and ids.
    pub fn to_block(&self) -> Result<SecretBlock> {
        if self.v > SECRET_FORMAT_VERSION {
            return Err(GrainError::unsupported(format!(
                "密码条目密文块版本 {} 不受支持",
                self.v
            )));
        }
        if self.v != SECRET_FORMAT_VERSION {
            return Err(invalid_context("v", "密码条目密文块版本非法", None));
        }
        validate_vault_id(&self.vault, "vault")?;
        let mut nonce = [0u8; NONCE_BYTES];
        nonce.copy_from_slice(&decode_b64("nonce", &self.nonce, NONCE_BYTES)?);
        let data = decode_b64_variable("data", &self.data)?;
        let mut tag = [0u8; TAG_BYTES];
        tag.copy_from_slice(&decode_b64("tag", &self.tag, TAG_BYTES)?);
        Ok(SecretBlock {
            v: self.v,
            vault: self.vault.clone(),
            nonce,
            data,
            tag,
        })
    }

    /// Render the full fenced block (including fences) for an entry Markdown
    /// file (`§5.3`).
    pub fn to_markdown_block(&self) -> String {
        let mut out = String::with_capacity(160);
        out.push_str("```");
        out.push_str(SECRET_BLOCK_FENCE);
        out.push('\n');
        out.push_str(&serde_yaml::to_string(self).unwrap_or_default());
        out.push_str("```\n");
        out
    }

    /// Parse the fenced `grain-secret` block from a password entry Markdown
    /// file. Missing/duplicated fences or malformed YAML are `E_IO` with
    /// `context.reason = secret_integrity`.
    pub fn extract_from_markdown(markdown: &str) -> Result<Self> {
        let body = extract_fenced_body(markdown).ok_or_else(|| {
            GrainError::io_reason("secret_integrity", "密码条目文件缺少 grain-secret 密文块")
        })?;
        serde_yaml::from_str::<Self>(&body)
            .map_err(|_| GrainError::io_reason("secret_integrity", "密码条目密文块格式损坏"))
    }
}

/// Return the text between the `grain-secret` fence lines.
fn extract_fenced_body(markdown: &str) -> Option<String> {
    let mut inside = false;
    let mut body = String::new();
    for line in markdown.lines() {
        let trimmed = line.trim_end_matches('\r');
        if !inside {
            if trimmed.trim() == format!("```{SECRET_BLOCK_FENCE}") {
                inside = true;
            }
            continue;
        }
        if trimmed.trim() == "```" {
            return Some(body);
        }
        body.push_str(trimmed);
        body.push('\n');
    }
    None
}

/// Read and decode the `grain-secret` block from an entry file's bytes
/// (tolerating a UTF-8 BOM and CRLF, like the note reader).
pub fn block_from_entry_bytes(bytes: &[u8]) -> Result<EncodedSecretBlock> {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    EncodedSecretBlock::extract_from_markdown(text)
}
