//! Machine-level agent credential materials (`docs/architecture.md` §5.13,
//! §6.6, §8.2; design D7/D8).
//!
//! Agent material lives **outside the data directory**, under a machine-level
//! state directory keyed by `dataDirKey = sha256(real data dir)[..16]`
//! (32 hex characters):
//!
//! * Windows: `%LOCALAPPDATA%\Grain\vault-agents\<dataDirKey>\<id>.json`
//! * Linux: `$XDG_STATE_HOME/grain/vault-agents/<dataDirKey>/<id>.json`
//!   (or `~/.local/state/grain/vault-agents/<dataDirKey>/`)
//! * tests: `GRAIN_TEST_VAULT_AGENT_DIR` overrides the `vault-agents` base
//!   directory.
//!
//! Each material is a v1 wrap plus `label` and
//! `fingerprint = sha256(authorization code)` (64 hex). Verification is
//! constant-time over the fingerprint, never creates an unlock session, never
//! caches, and is throttled per label. Missing/corrupt material is simply an
//! invalid agent and never affects the main vault.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::error::{GrainError, Result};
use crate::layout::DataDir;

use super::crypto::{self, format_grouped_hex, parse_hex_code, sha256_hex, KEY_BYTES};
use super::format::{
    self, rfc3339, validate_agent_label, AgentMaterialV1, KdfSpec, WrapType, WrapV1,
};
use super::kdf::{self, KekSource};
use super::session::AgentThrottle;

/// Environment override for the machine-level `vault-agents` base directory
/// (test hook; the data-directory key is appended below it).
pub const AGENT_DIR_ENV: &str = "GRAIN_TEST_VAULT_AGENT_DIR";
/// Directory name below the platform state root / `%LOCALAPPDATA%\Grain`.
pub const AGENTS_DIR_NAME: &str = "vault-agents";
/// Bytes of the one-time agent authorization code.
pub const AUTHORIZATION_BYTES: usize = 32;
/// Hex characters of the authorization code (`32 B`).
pub const AUTHORIZATION_HEX: usize = AUTHORIZATION_BYTES * 2;
/// Characters per display group (8 groups of 8 for a 32 B code).
pub const AUTHORIZATION_GROUP_CHARS: usize = 8;

/// Agent metadata exposed by `vault agent list` — never the authorization code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub label: String,
    pub fingerprint: String,
    pub created_at: String,
}

/// `vault agent list` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentList {
    pub agents: Vec<AgentInfo>,
}

/// Result of `vault agent create`; the authorization code is returned exactly
/// once and never stored in plaintext anywhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedAgent {
    pub label: String,
    /// Grouped authorization code (hyphens may be ignored on input).
    pub agent_key: String,
    pub fingerprint: String,
    pub created_at: String,
}

/// Result of `vault agent revoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevokedAgent {
    pub label: String,
    pub revoked: bool,
}

/// Verified agent identity. Holds the unwrapped DEK for the duration of one
/// entry operation; `Debug` never prints key material.
pub struct AgentIdentity {
    pub label: String,
    pub fingerprint: String,
    pub dek: Zeroizing<[u8; KEY_BYTES]>,
}

impl std::fmt::Debug for AgentIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentIdentity")
            .field("label", &self.label)
            .field("fingerprint", &self.fingerprint)
            .field("dek", &"<redacted>")
            .finish()
    }
}

/// One generic error for every invalid/revoked/locked agent credential: it must
/// not reveal whether a label exists (`§6.6`, spec "Agent credential
/// verification and throttling").
fn agent_auth_error() -> GrainError {
    GrainError::auth("agent 凭据无效或已撤销").with_reason("agent_credential")
}

/// Resolve the machine-level `vault-agents` base directory.
///
/// Windows `%LOCALAPPDATA%\Grain\vault-agents`, Linux
/// `$XDG_STATE_HOME/grain/vault-agents` (fallback `~/.local/state/...`). The
/// `GRAIN_TEST_VAULT_AGENT_DIR` environment variable overrides it.
pub fn machine_agents_base_dir() -> Result<PathBuf> {
    if let Some(value) = std::env::var_os(AGENT_DIR_ENV) {
        if !value.is_empty() {
            return Ok(PathBuf::from(value));
        }
    }
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA").ok_or_else(|| {
            GrainError::io_reason(
                "agent_dir_unresolved",
                "无法确定 agent 材料目录：LOCALAPPDATA 未设置",
            )
        })?;
        Ok(PathBuf::from(local).join("Grain").join(AGENTS_DIR_NAME))
    }
    #[cfg(unix)]
    {
        if let Some(state_home) = std::env::var_os("XDG_STATE_HOME") {
            if !state_home.is_empty() {
                return Ok(PathBuf::from(state_home)
                    .join("grain")
                    .join(AGENTS_DIR_NAME));
            }
        }
        let home = std::env::var_os("HOME").ok_or_else(|| {
            GrainError::io_reason(
                "agent_dir_unresolved",
                "无法确定 agent 材料目录：HOME 未设置",
            )
        })?;
        Ok(PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("grain")
            .join(AGENTS_DIR_NAME))
    }
    #[cfg(not(any(windows, unix)))]
    {
        Err(GrainError::io_reason(
            "agent_dir_unresolved",
            "当前平台不支持机器级 agent 材料目录",
        ))
    }
}

/// `dataDirKey = sha256(real data-directory path)[..16]` rendered as 32 hex.
///
/// The path is canonicalized (best effort for a directory that does not exist
/// yet: existing ancestors are canonicalized and the missing suffix appended),
/// so the key is stable across daemon restarts.
pub fn data_dir_key(data_dir: &DataDir) -> Result<String> {
    let real = stable_real_path(data_dir.root())?;
    let digest = sha256_hex(real.to_string_lossy().as_bytes());
    Ok(digest[..crypto::DATA_DIR_KEY_HEX].to_string())
}

fn stable_real_path(path: &Path) -> Result<PathBuf> {
    if let Ok(real) = std::fs::canonicalize(path) {
        return Ok(real);
    }
    let mut existing = path.to_path_buf();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return Err(GrainError::io_reason(
                "agent_dir_unresolved",
                format!("无法确定数据目录真实路径：{}", path.display()),
            ));
        };
        missing.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            return Err(GrainError::io_reason(
                "agent_dir_unresolved",
                format!("无法确定数据目录真实路径：{}", path.display()),
            ));
        };
        existing = parent.to_path_buf();
    }
    let mut real = std::fs::canonicalize(&existing).map_err(|error| {
        GrainError::io_reason(
            "agent_dir_unresolved",
            format!("无法确定数据目录真实路径 {}：{error}", existing.display()),
        )
    })?;
    for name in missing.iter().rev() {
        real.push(name);
    }
    Ok(real)
}

/// Store for the agent materials of one data directory.
#[derive(Debug, Clone)]
pub struct AgentStore {
    base: PathBuf,
    dir: PathBuf,
    data_dir_key: String,
}

impl AgentStore {
    /// Build a store from an explicit base directory and data-directory key.
    pub fn new(base: PathBuf, data_dir_key: String) -> Self {
        let dir = base.join(&data_dir_key);
        Self {
            base,
            dir,
            data_dir_key,
        }
    }

    /// Resolve the store for `data_dir`. `override_base` wins (test hook),
    /// otherwise the machine-level default (including `GRAIN_TEST_VAULT_AGENT_DIR`).
    pub fn resolve(data_dir: &DataDir, override_base: Option<&Path>) -> Result<Self> {
        let base = match override_base {
            Some(base) => base.to_path_buf(),
            None => machine_agents_base_dir()?,
        };
        let key = data_dir_key(data_dir)?;
        Ok(Self::new(base, key))
    }

    pub fn base_dir(&self) -> &Path {
        &self.base
    }

    /// `<vault-agents>/<dataDirKey>/` — never inside the data directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn data_dir_key(&self) -> &str {
        &self.data_dir_key
    }

    fn ensure_dirs(&self) -> Result<()> {
        format::ensure_private_dir(&self.base)?;
        format::ensure_private_dir(&self.dir)
    }

    /// Read every valid material, skipping missing/corrupt ones ("材料缺失/损坏
    /// 按无效处理"). Only directory-level IO failures propagate.
    pub fn read_all(&self) -> Result<Vec<(PathBuf, AgentMaterialV1)>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(GrainError::io_reason(
                    "agent_dir_read",
                    format!("读取 agent 材料目录失败 {}：{error}", self.dir.display()),
                ))
            }
        };
        let mut paths: Vec<PathBuf> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| {
                GrainError::io_reason(
                    "agent_dir_read",
                    format!("读取 agent 材料目录失败 {}：{error}", self.dir.display()),
                )
            })?;
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            if entry.path().is_file() {
                paths.push(entry.path());
            }
        }
        paths.sort();
        let mut materials = Vec::with_capacity(paths.len());
        for path in paths {
            if let Ok(material) = format::read_agent_material(&path) {
                materials.push((path, material));
            }
        }
        Ok(materials)
    }

    /// `vault agent list`: label/fingerprint/createdAt only, no unlock needed,
    /// sorted by label for deterministic output.
    pub fn list(&self) -> Result<Vec<AgentInfo>> {
        let mut agents: Vec<AgentInfo> = self
            .read_all()?
            .into_iter()
            .map(|(_, material)| AgentInfo {
                label: material.label,
                fingerprint: material.fingerprint,
                created_at: material.wrap.created_at,
            })
            .collect();
        agents.sort_by(|left, right| left.label.cmp(&right.label));
        Ok(agents)
    }

    /// Create one agent material and return the one-time authorization code.
    pub fn create(
        &self,
        dek: &[u8; KEY_BYTES],
        label: &str,
        now: DateTime<Utc>,
    ) -> Result<CreatedAgent> {
        validate_agent_label(label)?;
        self.ensure_dirs()?;
        if self
            .read_all()?
            .iter()
            .any(|(_, material)| material.label == label)
        {
            return Err(GrainError::conflict(format!(
                "label {label} 已存在，请先 revoke 或换一个 label"
            ))
            .with_reason("agent_label_exists"));
        }
        let authorization: [u8; AUTHORIZATION_BYTES] = crypto::random_array();
        let fingerprint = sha256_hex(&authorization);
        let wrapped = crypto::wrap_dek(&authorization, dek)?;
        let wrap = WrapV1::new_sealed(WrapType::Agent, KdfSpec::Raw, &wrapped, rfc3339(now));
        let material = AgentMaterialV1 {
            wrap,
            label: label.to_string(),
            fingerprint: fingerprint.clone(),
        };
        format::write_agent_material(&self.dir, &material)?;
        super::maybe_crash("agent.after_material");
        Ok(CreatedAgent {
            label: label.to_string(),
            agent_key: format_grouped_hex(&hex::encode(authorization), AUTHORIZATION_GROUP_CHARS),
            fingerprint,
            created_at: rfc3339(now),
        })
    }

    /// Revoke one agent by label: its material is removed and the authorization
    /// code becomes invalid immediately. Corrupt materials cannot be matched by
    /// label and are reported as `E_NOT_FOUND`.
    pub fn revoke(&self, label: &str) -> Result<RevokedAgent> {
        let matches: Vec<PathBuf> = self
            .read_all()?
            .into_iter()
            .filter(|(_, material)| material.label == label)
            .map(|(path, _)| path)
            .collect();
        if matches.is_empty() {
            return Err(GrainError::not_found(format!(
                "agent label 不存在：{label}"
            )));
        }
        for path in matches {
            std::fs::remove_file(&path).map_err(|error| {
                GrainError::io_reason(
                    "agent_material_delete",
                    format!("删除 agent 材料失败 {}：{error}", path.display()),
                )
            })?;
        }
        Ok(RevokedAgent {
            label: label.to_string(),
            revoked: true,
        })
    }
}

/// Normalize and decode a presented authorization code into its 32 raw bytes.
fn parse_authorization_code(key: &str) -> Option<[u8; AUTHORIZATION_BYTES]> {
    let bytes = parse_hex_code(key, AUTHORIZATION_HEX)?;
    let mut raw = [0u8; AUTHORIZATION_BYTES];
    raw.copy_from_slice(&bytes);
    Some(raw)
}

/// Verify an agent authorization code.
///
/// * every request really verifies (no caching, no session creation);
/// * the fingerprint comparison is constant-time over all valid materials;
/// * an unknown/malformed code is a cheap `E_AUTH` and never creates a bucket;
/// * once a known label is matched, its failures are throttled per label and a
///   lockout rejects even a correct code for that label;
/// * material missing/corrupt/revoked is simply invalid.
pub fn verify_agent(
    key: &str,
    store: &AgentStore,
    throttle: &mut AgentThrottle,
    now: DateTime<Utc>,
) -> Result<AgentIdentity> {
    let Some(authorization) = parse_authorization_code(key) else {
        return Err(agent_auth_error());
    };
    let presented = sha256_hex(&authorization);
    let materials = store.read_all().unwrap_or_default();
    let mut matched: Option<&AgentMaterialV1> = None;
    for (_, material) in &materials {
        if material.fingerprint.len() == presented.len()
            && material
                .fingerprint
                .as_bytes()
                .ct_eq(presented.as_bytes())
                .into()
        {
            matched = Some(material);
        }
    }
    let Some(material) = matched else {
        // Unknown fingerprint: reject cheaply, no failure bucket (`§6.6`).
        return Err(agent_auth_error());
    };
    let label = material.label.clone();
    if throttle.is_locked(&label, now) {
        return Err(agent_auth_error());
    }
    let wrapped = match material.wrap.wrapped_dek() {
        Ok(wrapped) => wrapped,
        Err(_) => {
            throttle.record_failure(&label, now);
            return Err(agent_auth_error());
        }
    };
    let kek = match kdf::derive_kek(KekSource::Raw(&authorization), &material.wrap.kdf) {
        Ok(kek) => kek,
        Err(_) => {
            throttle.record_failure(&label, now);
            return Err(agent_auth_error());
        }
    };
    match crypto::unwrap_dek(&kek, &wrapped.nonce, &wrapped.data, &wrapped.tag) {
        Ok(dek) => {
            throttle.record_success(&label);
            Ok(AgentIdentity {
                label,
                fingerprint: presented,
                dek,
            })
        }
        Err(_) => {
            throttle.record_failure(&label, now);
            Err(agent_auth_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    fn data_dir(dir: &tempfile::TempDir) -> DataDir {
        DataDir::resolve_with(Some(dir.path()), None, None).unwrap()
    }

    /// A store in an independent temporary machine-state directory (materials
    /// must live outside the data directory). The returned TempDir must be
    /// kept alive for the duration of the test.
    fn store(dir: &tempfile::TempDir) -> (tempfile::TempDir, AgentStore) {
        let data = data_dir(dir);
        let agent_root = tempfile::tempdir().unwrap();
        let store = AgentStore::resolve(&data, Some(agent_root.path())).unwrap();
        (agent_root, store)
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-06T10:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn data_dir_key_is_deterministic_and_path_derived() {
        let dir = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        let first = data_dir_key(&data).unwrap();
        let second = data_dir_key(&data).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let other = tempfile::tempdir().unwrap();
        assert_ne!(first, data_dir_key(&data_dir(&other)).unwrap());
        // The key is the sha256 prefix of the real path, not the raw path.
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let expected = sha256_hex(real.to_string_lossy().as_bytes())[..32].to_string();
        assert_eq!(first, expected);
    }

    #[test]
    fn create_list_and_revoke_work_without_exposing_the_code() {
        let dir = tempfile::tempdir().unwrap();
        let (_agent_root, store) = store(&dir);
        let dek = [5u8; KEY_BYTES];
        let created = store.create(&dek, "ci", now()).unwrap();
        assert_eq!(created.label, "ci");
        assert_eq!(created.fingerprint.len(), 64);
        let normalized = crypto::normalize_hex_input(&created.agent_key);
        assert_eq!(normalized.len(), 64);
        assert!(normalized.bytes().all(|byte| byte.is_ascii_hexdigit()));
        // fingerprint is sha256 of the authorization code.
        assert_eq!(
            created.fingerprint,
            sha256_hex(&hex::decode(&normalized).unwrap())
        );
        // The material lives outside the data directory.
        assert!(!store.dir().starts_with(dir.path()));
        assert!(store.dir().is_dir());
        // list exposes only label/fingerprint/createdAt.
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].label, "ci");
        assert_eq!(listed[0].fingerprint, created.fingerprint);
        // A second label is listed too; duplicate label is E_CONFLICT.
        store.create(&dek, "laptop", now()).unwrap();
        assert_eq!(store.list().unwrap().len(), 2);
        assert_eq!(
            store.create(&dek, "ci", now()).unwrap_err().code,
            ErrorCode::Conflict
        );
        // Revoked material is gone and revoking twice is E_NOT_FOUND.
        let revoked = store.revoke("ci").unwrap();
        assert!(revoked.revoked);
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(store.revoke("ci").unwrap_err().code, ErrorCode::NotFound);
    }

    #[test]
    fn verify_agent_accepts_only_valid_material() {
        let dir = tempfile::tempdir().unwrap();
        let (_agent_root, store) = store(&dir);
        let dek = [6u8; KEY_BYTES];
        let created = store.create(&dek, "ci", now()).unwrap();
        let mut throttle = AgentThrottle::new(5, 60);
        // Hyphens, whitespace and case are ignored on input.
        let noisy = format!(
            "  {}  ",
            created.agent_key.to_uppercase().replace('-', " - ")
        );
        let identity = verify_agent(&noisy, &store, &mut throttle, now()).unwrap();
        assert_eq!(identity.label, "ci");
        assert_eq!(identity.fingerprint, created.fingerprint);
        assert_eq!(*identity.dek, dek);
        assert_eq!(throttle.bucket_count(), 0);

        // Unknown code: E_AUTH and no bucket.
        let error = verify_agent(&"00".repeat(32), &store, &mut throttle, now()).unwrap_err();
        assert_eq!(error.code, ErrorCode::Auth);
        assert_eq!(throttle.bucket_count(), 0);
        // Malformed code: E_AUTH, no bucket.
        assert_eq!(
            verify_agent("not-a-key", &store, &mut throttle, now())
                .unwrap_err()
                .code,
            ErrorCode::Auth
        );
        assert_eq!(throttle.bucket_count(), 0);

        // Revoked code no longer validates.
        store.revoke("ci").unwrap();
        assert_eq!(
            verify_agent(&created.agent_key, &store, &mut throttle, now())
                .unwrap_err()
                .code,
            ErrorCode::Auth
        );
    }

    #[test]
    fn corrupt_materials_are_skipped_and_treated_as_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let (_agent_root, store) = store(&dir);
        let dek = [7u8; KEY_BYTES];
        let created = store.create(&dek, "ci", now()).unwrap();
        let other = store.create(&dek, "laptop", now()).unwrap();
        let third = store.create(&dek, "broken", now()).unwrap();
        // Corrupt the "broken" material (truncate it).
        let mut throttle = AgentThrottle::new(5, 60);
        let broken_path = store
            .read_all()
            .unwrap()
            .into_iter()
            .find(|(_, material)| material.label == "broken")
            .map(|(path, _)| path)
            .unwrap();
        std::fs::write(&broken_path, b"{truncated").unwrap();
        // list skips the corrupt material without failing the command.
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|agent| agent.label != "broken"));
        // The corrupt agent is simply invalid; healthy ones still verify.
        assert_eq!(
            verify_agent(&other.agent_key, &store, &mut throttle, now())
                .unwrap()
                .label,
            "laptop"
        );
        assert_eq!(
            verify_agent(&created.agent_key, &store, &mut throttle, now())
                .unwrap()
                .label,
            "ci"
        );
        assert_eq!(
            verify_agent(&third.agent_key, &store, &mut throttle, now())
                .unwrap_err()
                .code,
            ErrorCode::Auth
        );
        // Corrupt material cannot be revoked by label: treated as not found.
        assert_eq!(
            store.revoke("broken").unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    #[test]
    fn per_label_throttle_locks_only_that_label() {
        let dir = tempfile::tempdir().unwrap();
        let (_agent_root, store) = store(&dir);
        let dek = [8u8; KEY_BYTES];
        let first = store.create(&dek, "ci", now()).unwrap();
        let second = store.create(&dek, "laptop", now()).unwrap();
        let mut throttle = AgentThrottle::new(2, 60);
        // Tamper with the "ci" material so its wrapped DEK can never unwrap,
        // then fail twice; a different label must keep working.
        let ci_path = store
            .read_all()
            .unwrap()
            .into_iter()
            .find(|(_, material)| material.label == "ci")
            .map(|(path, _)| path)
            .unwrap();
        // Break the ciphertext: fingerprint still matches, unwrap must fail.
        let mut material = super::format::read_agent_material(&ci_path).unwrap();
        material.wrap.data = crypto::encode_b64(&[0u8; KEY_BYTES]);
        std::fs::write(&ci_path, serde_json::to_string(&material).unwrap()).unwrap();
        for _ in 0..2 {
            assert_eq!(
                verify_agent(&first.agent_key, &store, &mut throttle, now())
                    .unwrap_err()
                    .code,
                ErrorCode::Auth
            );
        }
        assert!(throttle.is_locked("ci", now()));
        // Correct code for the locked label is rejected while locked.
        assert_eq!(
            verify_agent(&first.agent_key, &store, &mut throttle, now())
                .unwrap_err()
                .code,
            ErrorCode::Auth
        );
        // Another label is unaffected.
        assert_eq!(
            verify_agent(&second.agent_key, &store, &mut throttle, now())
                .unwrap()
                .label,
            "laptop"
        );
        // After the lock window the label is eligible again (the material is
        // still corrupt, so it fails once and re-arms the bucket).
        assert!(!throttle.is_locked("ci", now() + chrono::Duration::seconds(60)));
    }

    #[test]
    fn data_directory_contains_no_agent_material() {
        let dir = tempfile::tempdir().unwrap();
        let agent_root = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        let store = AgentStore::resolve(&data, Some(agent_root.path())).unwrap();
        store.create(&[1u8; KEY_BYTES], "ci", now()).unwrap();
        assert!(!store.dir().starts_with(data.root()));
        assert!(store.dir().is_dir());
        // Walk the data directory: no file may contain the material JSON.
        let mut stack = vec![data.root().to_path_buf()];
        while let Some(current) = stack.pop() {
            for entry in std::fs::read_dir(&current).unwrap() {
                let entry = entry.unwrap();
                if entry.path().is_dir() {
                    stack.push(entry.path());
                } else {
                    let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
                    assert!(
                        !text.contains("\"fingerprint\""),
                        "agent material leaked into {}",
                        entry.path().display()
                    );
                }
            }
        }
    }

    #[test]
    fn agent_dir_env_override_is_applied() {
        let dir = tempfile::tempdir().unwrap();
        let agent_root = tempfile::tempdir().unwrap();
        let data = data_dir(&dir);
        let base = agent_root.path().join("env-state");
        // This test mutates a process-wide variable, so it preserves and
        // restores the previous value and serializes with other env-hook users.
        let _guard = crate::vault::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os(AGENT_DIR_ENV);
        std::env::set_var(AGENT_DIR_ENV, &base);
        let resolved = AgentStore::resolve(&data, None);
        match previous {
            Some(value) => std::env::set_var(AGENT_DIR_ENV, value),
            None => std::env::remove_var(AGENT_DIR_ENV),
        }
        drop(_guard);
        let resolved = resolved.unwrap();
        assert_eq!(resolved.base_dir(), base.as_path());
        assert_eq!(
            resolved.dir(),
            base.join(data_dir_key(&data).unwrap()).as_path()
        );
    }

    #[test]
    fn authorization_code_and_keyfile_constants_stay_documented() {
        use crate::vault::crypto::{KEYFILE_BYTES, NONCE_BYTES, SALT_BYTES, TAG_BYTES};
        assert_eq!(AUTHORIZATION_BYTES, 32);
        assert_eq!(AUTHORIZATION_HEX, 64);
        assert_eq!(KEYFILE_BYTES, 48);
        assert_eq!((NONCE_BYTES, SALT_BYTES, TAG_BYTES), (12, 16, 16));
    }
}
