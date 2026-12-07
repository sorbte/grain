//! Password-vault domain services (`docs/architecture.md` §5.3, §5.11-§5.13,
//! §6.6, §8.2-§8.4; design D1-D14).
//!
//! [`VaultManager`] is the single in-process owner of vault state: the DEK
//! session, in-memory failure throttles, the keyring cache and agent
//! verification. The daemon (`grain-server`) owns exactly one manager and the
//! CLI never opens vault files directly (design D2). All results are
//! `serde`-serializable domain types and all failures use the stable
//! [`crate::error::GrainError`] codes.
//!
//! Core is synchronous. Blocking calls (argon2 derivation, keyring probes,
//! filesystem IO) must be invoked from a blocking thread by the daemon; the
//! manager itself serializes derivations with a [`kdf::SingleFlight`] queue and
//! vault mutations with an internal mutation lock.

pub mod agent;
pub mod crypto;
pub mod entry;
pub mod format;
pub mod kdf;
pub mod keyring;
pub mod keys;
pub mod password;
pub mod session;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::config::Settings;
use crate::constants::{LIST_LIMIT_DEFAULT, LIST_LIMIT_MAX};
use crate::error::{ErrorCode, GrainError, Result};
use crate::layout::DataDir;

use agent::{AgentIdentity, AgentList, AgentStore, CreatedAgent, RevokedAgent};
use crypto::{
    normalize_entry_path, parse_hex_code, verify_entry_containment, SecretBlock, SecretPayload,
    KEY_BYTES,
};
use format::{KdfSpec, VaultStateV1, WrapType, WrapV1};
use keyring::{CachedSessionV1, KeyringStatus, SystemBackend};
use session::{AgentThrottle, Clock, FailureThrottle, SessionStatus, VaultSession, VaultState};

// ---------------------------------------------------------------------------
// Configuration snapshot (appendix A `vault.*`)
// ---------------------------------------------------------------------------

/// Immutable snapshot of the `vault.*` settings used by the manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VaultConfig {
    pub session_ttl_seconds: u64,
    pub persist_session: bool,
    pub unlock_max_attempts: u32,
    pub unlock_lock_seconds: u64,
    pub agent_max_failures: u32,
    pub agent_lock_seconds: u64,
}

impl VaultConfig {
    /// Read the documented defaults/ranges from [`Settings`] (appendix A).
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            session_ttl_seconds: settings
                .get_u64("vault.sessionTtlSeconds")
                .clamp(60, 86_400),
            persist_session: settings.get_bool("vault.persistSession"),
            unlock_max_attempts: settings.get_u64("vault.unlockMaxAttempts").clamp(1, 20) as u32,
            unlock_lock_seconds: settings.get_u64("vault.unlockLockSeconds").clamp(1, 3600),
            agent_max_failures: settings.get_u64("vault.agentMaxFailures").clamp(1, 100) as u32,
            agent_lock_seconds: settings.get_u64("vault.agentLockSeconds").clamp(1, 3600),
        }
    }

    pub fn with_session_ttl(mut self, seconds: u64) -> Self {
        self.session_ttl_seconds = seconds.clamp(60, 86_400);
        self
    }

    pub fn with_persist_session(mut self, persist: bool) -> Self {
        self.persist_session = persist;
        self
    }

    fn session_ttl(&self) -> Duration {
        Duration::seconds(self.session_ttl_seconds as i64)
    }
}

// ---------------------------------------------------------------------------
// Construction options (clock / keyring / agent dir injection for tests)
// ---------------------------------------------------------------------------

/// Construction options. Production callers use [`VaultManager::open_readonly`];
/// tests inject a manual clock, a fake keyring backend and an agent state
/// directory so no real user data or OS keyring is touched.
#[derive(Clone, Default)]
pub struct VaultOptions {
    pub clock: Option<Arc<dyn Clock>>,
    pub keyring: Option<Arc<dyn keyring::Backend>>,
    /// Overrides the machine-level `vault-agents` base directory.
    pub agent_base_dir: Option<PathBuf>,
}

impl fmt::Debug for VaultOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VaultOptions")
            .field("clock", &self.clock.is_some())
            .field("keyring", &self.keyring.is_some())
            .field("agent_base_dir", &self.agent_base_dir)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Public request/response types (serde-serializable for IPC)
// ---------------------------------------------------------------------------

/// One unlock credential: exactly one of password / recovery code / keyfile
/// (`§6.6`). `Debug` never prints secret material.
#[derive(Clone, PartialEq, Eq)]
pub enum UnlockCredential {
    Password(String),
    RecoveryCode(String),
    Keyfile(PathBuf),
}

impl UnlockCredential {
    pub fn password(value: impl Into<String>) -> Self {
        Self::Password(value.into())
    }

    pub fn recovery_code(value: impl Into<String>) -> Self {
        Self::RecoveryCode(value.into())
    }

    pub fn keyfile(path: impl Into<PathBuf>) -> Self {
        Self::Keyfile(path.into())
    }
}

impl fmt::Debug for UnlockCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnlockCredential::Password(_) => formatter.write_str("Password(<redacted>)"),
            UnlockCredential::RecoveryCode(_) => formatter.write_str("RecoveryCode(<redacted>)"),
            UnlockCredential::Keyfile(path) => {
                formatter.debug_tuple("Keyfile").field(path).finish()
            }
        }
    }
}

/// Credential presented to entry operations (`seal_entry`/`open_entry`), used by
/// the `p1-secrets-agent` tool surface. A human session uses the current
/// in-memory session (lazily restored from the keyring when allowed); an agent
/// key is verified on every request without creating a session.
#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    HumanSession,
    AgentKey(String),
}

impl Credential {
    pub fn agent_key(value: impl Into<String>) -> Self {
        Self::AgentKey(value.into())
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Credential::HumanSession => formatter.write_str("HumanSession"),
            Credential::AgentKey(_) => formatter.write_str("AgentKey(<redacted>)"),
        }
    }
}

/// Result of `vault init`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitOutcome {
    pub vault_id: String,
    /// One-time recovery code (8 hyphenated groups of 8 hex characters).
    pub recovery_code: String,
}

/// Result of `vault unlock` (`§7.4`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnlockOutcome {
    pub vault_id: String,
    /// `null` for a persistent (non-expiring) session.
    pub expires_at: Option<String>,
    pub persistent: bool,
}

/// Result of `vault lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockOutcome {
    pub locked: bool,
}

/// `vault status` result (`§7.7`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultStatus {
    pub exists: bool,
    pub locked: bool,
    pub vault_id: Option<String>,
    pub session: Option<SessionStatus>,
}

/// One `vault list` entry: plaintext frontmatter metadata only (`§5.3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultEntryMeta {
    pub path: String,
    pub title: String,
    pub created: String,
    pub updated: String,
}

/// `vault list` result (`§7.4`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultList {
    pub entries: Vec<VaultEntryMeta>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
}

/// One read-only vault problem found by [`VaultManager::inspect`] (used by
/// `doctor check`; never modifies vault files and never probes the keyring).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultInspectionIssue {
    /// Stable error code (`E_IO`/`E_UNSUPPORTED`/`E_INVALID`) describing the
    /// failed read/version/field validation.
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Read-only summary of the wraps present on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultWrapSummary {
    pub password: usize,
    pub recovery: usize,
    pub keyfile: usize,
    pub agent: usize,
    /// Wrap ids whose recorded KDF parameters violate the reader-side limits
    /// (§5.13 DoS guard); such wraps are never used for derivation.
    pub invalid_kdf: Vec<String>,
}

/// Read-only vault state for `doctor check` / diagnostics (`§10.3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultInspection {
    pub exists: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_id: Option<String>,
    /// Persisted `lockPending` (missing state file reports `false`; the runtime
    /// still treats a missing file as fail-closed true).
    pub lock_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_issue: Option<VaultInspectionIssue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_issue: Option<VaultInspectionIssue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wraps_issue: Option<VaultInspectionIssue>,
    pub wraps: VaultWrapSummary,
    pub keyfile_wrap_present: bool,
}

/// Read-only agent material summary for `doctor check` (machine-level directory;
/// no unlock, no keyring probe, no material mutation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultAgentInspection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    pub dir_exists: bool,
    /// Private-permission check of the material directory (false when missing or
    /// not confirmed private).
    pub dir_private: bool,
    pub material_count: usize,
    /// `.json` files that fail format/version/fingerprint validation.
    pub corrupt_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<VaultInspectionIssue>,
}

// ---------------------------------------------------------------------------
// Internal state
// ---------------------------------------------------------------------------

struct ManagerState {
    vault: VaultState,
    meta: Option<format::MetaV1>,
    /// Corrupt/unreadable committed metadata: operations report `E_IO` and the
    /// file is never overwritten (design D12).
    meta_error: Option<GrainError>,
    throttle: FailureThrottle,
    agent_throttle: AgentThrottle,
    keyring_status: KeyringStatus,
    /// True when this process wrote or restored a keyring cache entry that a
    /// later `lock` must delete (fail closed when deletion is impossible).
    cache_written: bool,
    /// Monotonic counter bumped whenever the in-memory DEK is cleared. A lazy
    /// keyring restore captures it before reading the cache and only installs
    /// the session if no lock/TTL expiry/shutdown happened in the meantime, so a
    /// restore that races an explicit lock cannot resurrect the DEK.
    lock_generation: u64,
}

/// The vault service facade.
pub struct VaultManager {
    data_dir: DataDir,
    config: VaultConfig,
    clock: Arc<dyn Clock>,
    keyring: Arc<dyn keyring::Backend>,
    agent_store: Option<AgentStore>,
    agent_store_error: Option<GrainError>,
    data_dir_key: Option<String>,
    state: Mutex<ManagerState>,
    derivation: kdf::SingleFlight,
    mutation: Mutex<()>,
}

fn credential_error() -> GrainError {
    // Identical for wrong password / wrong recovery code / lockout / no matching
    // wrap: the caller must not learn whether a credential was correct (§6.6).
    GrainError::auth("凭据无效，无法解锁密码库").with_reason("credential_mismatch")
}

fn locked_error() -> GrainError {
    GrainError::auth("密码库已锁定或未解锁").with_reason("vault_locked")
}

fn inspection_issue(error: &GrainError) -> VaultInspectionIssue {
    VaultInspectionIssue {
        code: error.code.as_str().to_string(),
        reason: error.reason().map(str::to_string),
    }
}

/// Debug-build-only crash injection for the documented fault matrix
/// (`§10.1`, design D13).
///
/// `GRAIN_TEST_VAULT_CRASH` accepts a comma-separated list of crash point
/// names; a matching point exits the process immediately *without* unwinding
/// or cleanup (equivalent to `kill -9` for state on disk) so the recovery
/// semantics can be verified from the outside. Release builds compile the body
/// to a no-op, so production never contains the hook.
pub const CRASH_POINT_ENV: &str = "GRAIN_TEST_VAULT_CRASH";

pub(crate) fn maybe_crash(point: &str) {
    #[cfg(debug_assertions)]
    {
        let configured = std::env::var(CRASH_POINT_ENV).unwrap_or_default();
        if configured
            .split(',')
            .map(str::trim)
            .any(|candidate| candidate == point)
        {
            std::process::exit(86);
        }
    }
    let _ = point;
}

fn not_initialized_error() -> GrainError {
    GrainError::not_found("密码库未初始化，请先运行 grain vault init").with_reason("vault_missing")
}

impl VaultManager {
    /// Open a manager without unlocking anything and without creating user
    /// skeleton or vault files (`§4.3` step 8, design D12).
    ///
    /// Corrupt committed metadata does not fail construction (the daemon must
    /// still serve notes); it is remembered and reported by [`Self::status`] and
    /// vault operations as `E_IO`.
    pub fn open_readonly(data_dir: &DataDir, settings: &Settings) -> Result<Self> {
        Self::open_with_options(data_dir, settings, VaultOptions::default())
    }

    /// Like [`Self::open_readonly`] with injectable clock/keyring/agent state.
    pub fn open_with_options(
        data_dir: &DataDir,
        settings: &Settings,
        options: VaultOptions,
    ) -> Result<Self> {
        let config = VaultConfig::from_settings(settings);
        let clock = options
            .clock
            .unwrap_or_else(|| Arc::new(session::SystemClock));
        let keyring = options
            .keyring
            .or_else(keyring::test_memory_backend)
            .unwrap_or_else(|| Arc::new(SystemBackend));
        let (meta, meta_error) = match format::read_meta(data_dir) {
            Ok(meta) => (meta, None),
            Err(error) => (None, Some(error)),
        };
        let exists = meta.is_some() || meta_error.is_some();
        // Missing/unreadable state means lockPending=true (fail closed, §6.6).
        let lock_pending = match format::read_vault_state(data_dir) {
            Ok(Some(state)) => state.lock_pending,
            Ok(None) | Err(_) => true,
        };
        let vault = if exists {
            VaultState::Locked { lock_pending }
        } else {
            VaultState::NoVault
        };
        let (agent_store, agent_store_error) =
            match AgentStore::resolve(data_dir, options.agent_base_dir.as_deref()) {
                Ok(store) => (Some(store), None),
                Err(error) => (None, Some(error)),
            };
        let data_dir_key = agent::data_dir_key(data_dir).ok();
        let state = ManagerState {
            vault,
            meta,
            meta_error,
            throttle: FailureThrottle::new(config.unlock_max_attempts, config.unlock_lock_seconds),
            agent_throttle: AgentThrottle::new(
                config.agent_max_failures,
                config.agent_lock_seconds,
            ),
            keyring_status: KeyringStatus::unprobed(),
            cache_written: false,
            lock_generation: 0,
        };
        Ok(Self {
            data_dir: data_dir.clone(),
            config,
            clock,
            keyring,
            agent_store,
            agent_store_error,
            data_dir_key,
            state: Mutex::new(state),
            derivation: kdf::SingleFlight::new(),
            mutation: Mutex::new(()),
        })
    }

    pub fn data_dir(&self) -> &DataDir {
        &self.data_dir
    }

    pub fn config(&self) -> VaultConfig {
        self.config
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    fn agent_store(&self) -> Result<&AgentStore> {
        match (&self.agent_store, &self.agent_store_error) {
            (Some(store), _) => Ok(store),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => Err(GrainError::io_reason(
                "agent_dir_unresolved",
                "机器级 agent 材料目录未初始化",
            )),
        }
    }

    fn require_meta(&self) -> Result<format::MetaV1> {
        let state = self.state.lock();
        if let Some(error) = &state.meta_error {
            return Err(error.clone());
        }
        state.meta.clone().ok_or_else(not_initialized_error)
    }

    /// `§8.3` fail-closed permission check for an existing vault.
    ///
    /// Wider-than-private permissions on `secrets/`, `secrets/.vault/`, the
    /// wraps, `meta.json` or `vault-state.json` make vault operations return
    /// `E_IO`; the repair path is the explicit `grain doctor check --fix-acl`
    /// (never a silent chmod/ACL change on every read). A data directory without
    /// a committed `meta.json` has no vault to protect and is left untouched.
    fn verify_vault_permissions(&self) -> Result<()> {
        if !format::meta_path(&self.data_dir).is_file() {
            return Ok(());
        }
        for directory in [
            self.data_dir.secrets_dir(),
            format::vault_dir(&self.data_dir),
            format::wraps_dir(&self.data_dir),
        ] {
            if directory.is_dir() {
                crate::platform::verify_private(&directory, true)?;
            }
        }
        for file in [
            format::meta_path(&self.data_dir),
            format::vault_state_path(&self.data_dir),
        ] {
            if file.is_file() {
                crate::platform::verify_private(&file, false)?;
            }
        }
        if let Ok(entries) = std::fs::read_dir(format::wraps_dir(&self.data_dir)) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && path
                        .extension()
                        .map(|extension| extension == "json")
                        .unwrap_or(false)
                {
                    crate::platform::verify_private(&path, false)?;
                }
            }
        }
        Ok(())
    }

    fn set_meta(&self, meta: format::MetaV1) {
        let mut state = self.state.lock();
        state.meta = Some(meta);
        state.meta_error = None;
    }

    // -----------------------------------------------------------------------
    // status / list (read-only)
    // -----------------------------------------------------------------------

    /// Truthful read-only status. Never unlocks, creates files or takes the
    /// write lock; corrupt committed metadata is `E_IO` (`§6.6`, design D12).
    pub fn status(&self) -> Result<VaultStatus> {
        self.verify_vault_permissions()?;
        let now = self.now();
        let mut state = self.state.lock();
        if let Some(error) = &state.meta_error {
            return Err(error.clone());
        }
        expire_session(&mut state, now);
        let vault_id = state.meta.as_ref().map(|meta| meta.vault_id.clone());
        Ok(match &state.vault {
            VaultState::NoVault => VaultStatus {
                exists: false,
                locked: true,
                vault_id: None,
                session: None,
            },
            VaultState::Locked { .. } => VaultStatus {
                exists: true,
                locked: true,
                vault_id,
                session: None,
            },
            VaultState::Unlocked(session) => VaultStatus {
                exists: true,
                locked: false,
                vault_id,
                session: Some(session.status()),
            },
        })
    }

    /// Apply an external change to `secrets/.vault/**` (a git pull, §6.7/D4).
    ///
    /// Invalidates the in-memory session (the old DEK must not be used against
    /// new metadata) and re-reads `meta.json` read-only. Never unlocks, never
    /// writes, never creates the `secrets/` skeleton: notes/index operations keep
    /// working while vault operations follow the documented `E_AUTH`/`E_IO`
    /// behavior (`§10.3` for corrupt metadata).
    pub fn reload_after_external_change(&self) {
        let (meta, meta_error) = match format::read_meta(&self.data_dir) {
            Ok(meta) => (meta, None),
            Err(error) => (None, Some(error)),
        };
        // Missing/unreadable `vault-state.json` still means lockPending=true.
        let lock_pending = match format::read_vault_state(&self.data_dir) {
            Ok(Some(state)) => state.lock_pending,
            Ok(None) | Err(_) => true,
        };
        let mut state = self.state.lock();
        state.lock_generation = state.lock_generation.wrapping_add(1);
        state.meta = meta.clone();
        state.meta_error = meta_error;
        state.vault = if meta.is_some() || state.meta_error.is_some() {
            VaultState::Locked { lock_pending }
        } else {
            VaultState::NoVault
        };
    }

    /// `vault list`: plaintext frontmatter metadata of `secrets/*.md`, no unlock
    /// needed, no user skeleton created, no write lock, path-ascending.
    pub fn list(&self, limit: Option<usize>, offset: Option<usize>) -> Result<VaultList> {
        if let Some(limit) = limit {
            if limit == 0 || limit > LIST_LIMIT_MAX {
                return Err(GrainError::invalid_field(
                    "limit",
                    format!("vault list 的 limit 必须在 1..={LIST_LIMIT_MAX} 之间，实际 {limit}"),
                ));
            }
        }
        let limit = limit.unwrap_or(LIST_LIMIT_DEFAULT);
        let offset = offset.unwrap_or(0);
        let mut entries: Vec<VaultEntryMeta> = Vec::new();
        let secrets_dir = self.data_dir.secrets_dir();
        match std::fs::read_dir(&secrets_dir) {
            Ok(iter) => {
                for entry in iter {
                    let entry = entry.map_err(|error| {
                        GrainError::io_reason(
                            "vault_list_read",
                            format!("读取 secrets/ 失败：{error}"),
                        )
                    })?;
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with('.') || !name.ends_with(".md") {
                        continue;
                    }
                    let path = entry.path();
                    if !path.is_file() {
                        continue;
                    }
                    // Never fails on a single tolerance read; a malformed entry
                    // is listed with empty metadata instead of breaking the list.
                    let bytes = match std::fs::read(&path) {
                        Ok(bytes) => bytes,
                        Err(_) => continue,
                    };
                    let parsed = crate::notes::parse_note(&bytes);
                    let frontmatter = parsed.frontmatter.unwrap_or_default();
                    entries.push(VaultEntryMeta {
                        path: format!("{}/{}", crate::constants::SECRETS_DIR_NAME, name),
                        title: frontmatter.title,
                        created: frontmatter.created,
                        updated: frontmatter.updated,
                    });
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(GrainError::io_reason(
                    "vault_list_read",
                    format!("读取 secrets/ 失败 {}：{error}", secrets_dir.display()),
                ))
            }
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        let total = entries.len();
        let entries = entries
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect::<Vec<_>>();
        Ok(VaultList {
            entries,
            total,
            limit,
            offset,
        })
    }

    /// Read-only vault inspection for `doctor check` and diagnostics.
    ///
    /// Reads `meta.json`, `vault-state.json` and every wrap from disk and
    /// validates them, but never writes, unlocks, probes the keyring or changes
    /// runtime state. Corrupt/unreadable committed files are reported in the
    /// returned structure (not as errors) so `doctor` can keep checking the rest
    /// of the data directory (`§10.3`).
    pub fn inspect(&self) -> VaultInspection {
        let meta_result = format::read_meta(&self.data_dir);
        let (exists, vault_id, metadata_issue) = match &meta_result {
            Ok(Some(meta)) => (true, Some(meta.vault_id.clone()), None),
            Ok(None) => (false, None, None),
            Err(error) => (true, None, Some(inspection_issue(error))),
        };
        let (lock_pending, state_issue) = match format::read_vault_state(&self.data_dir) {
            Ok(Some(state)) => (state.lock_pending, None),
            Ok(None) => (false, None),
            Err(error) => (true, Some(inspection_issue(&error))),
        };
        let mut wraps = VaultWrapSummary::default();
        let mut wraps_issue = None;
        match format::read_wraps(&self.data_dir) {
            Ok(found) => {
                for wrap in &found {
                    match wrap.wrap_type {
                        WrapType::Password => wraps.password += 1,
                        WrapType::Recovery => wraps.recovery += 1,
                        WrapType::Keyfile => wraps.keyfile += 1,
                        WrapType::Agent => wraps.agent += 1,
                    }
                    if kdf::validate_kdf_spec(&wrap.kdf).is_err() {
                        wraps.invalid_kdf.push(wrap.id.clone());
                    }
                }
            }
            Err(error) => {
                wraps_issue = Some(inspection_issue(&error));
            }
        }
        VaultInspection {
            exists,
            vault_id,
            lock_pending,
            metadata_issue,
            state_issue,
            wraps_issue,
            keyfile_wrap_present: wraps.keyfile > 0,
            wraps,
        }
    }

    /// Read-only agent material summary for `doctor check`: counts valid and
    /// corrupt material files and checks the directory permissions, without
    /// unlocking, probing the keyring or touching any material.
    pub fn inspect_agents(&self) -> VaultAgentInspection {
        let Some(store) = &self.agent_store else {
            return VaultAgentInspection {
                dir: None,
                dir_exists: false,
                dir_private: false,
                material_count: 0,
                corrupt_count: 0,
                issue: self.agent_store_error.as_ref().map(inspection_issue),
            };
        };
        let dir = store.dir();
        let dir_exists = dir.is_dir();
        let dir_private = dir_exists && crate::platform::verify_private(dir, true).is_ok();
        let mut material_count = 0usize;
        let mut corrupt_count = 0usize;
        if dir_exists {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with('.') || !name.ends_with(".json") {
                        continue;
                    }
                    if !entry.path().is_file() {
                        continue;
                    }
                    if format::read_agent_material(&entry.path()).is_ok() {
                        material_count += 1;
                    } else {
                        corrupt_count += 1;
                    }
                }
            }
        }
        VaultAgentInspection {
            dir: Some(dir.display().to_string()),
            dir_exists,
            dir_private,
            material_count,
            corrupt_count,
            issue: None,
        }
    }

    // -----------------------------------------------------------------------
    // init / unlock / lock / passwd
    // -----------------------------------------------------------------------

    /// `vault init`: create the vault exactly once, writing wraps first and
    /// `meta.json` last. No session is created. Keyfile is generated when the
    /// given path does not exist.
    pub fn init(&self, password: &str, keyfile: Option<&Path>) -> Result<InitOutcome> {
        let _ = password::check_password(password)?;
        let _mutation = self.mutation.lock();
        if format::meta_path(&self.data_dir).exists() {
            return Err(GrainError::conflict("密码库已存在，拒绝覆盖").with_reason("vault_exists"));
        }
        {
            let state = self.state.lock();
            if state.meta.is_some() || state.meta_error.is_some() {
                return Err(
                    GrainError::conflict("密码库已存在，拒绝覆盖").with_reason("vault_exists")
                );
            }
        }
        // Resolve/generate the keyfile before any vault file is written.
        let keyfile = match keyfile {
            Some(path) => Some(format::ensure_keyfile(path)?),
            None => None,
        };
        let now = self.now();
        let created_at = format::rfc3339(now);
        let dek: Zeroizing<[u8; KEY_BYTES]> = Zeroizing::new(crypto::random_array());
        let vault_id = crypto::random_hex(crypto::VAULT_ID_HEX / 2);
        let recovery: [u8; crypto::RECOVERY_BYTES] = crypto::random_array();

        format::ensure_vault_dirs(&self.data_dir)?;
        // A crash between wraps and meta.json leaves residual wraps that must
        // never resurrect an old DEK: the retry starts from a clean wraps dir.
        format::clear_residual_wraps(&self.data_dir)?;

        let password_salt: [u8; crypto::SALT_BYTES] = crypto::random_array();
        let params = kdf::Argon2idParams::for_new_wrap(password_salt);
        let password_kek = self
            .derivation
            .run(|| kdf::derive_argon2id(password, &params))?;
        write_wrap(
            &self.data_dir,
            WrapType::Password,
            params.to_spec(),
            &password_kek,
            &dek,
            &created_at,
        )?;
        maybe_crash("init.after_password_wrap");
        let recovery_wrapped = crypto::wrap_dek(&recovery, &dek)?;
        let recovery_wrap = WrapV1::new_sealed(
            WrapType::Recovery,
            KdfSpec::Raw,
            &recovery_wrapped,
            created_at.clone(),
        );
        format::write_wrap(&self.data_dir, &recovery_wrap)?;
        maybe_crash("init.after_recovery_wrap");
        if let Some(keyfile) = keyfile {
            let keyfile_kek =
                kdf::derive_keyfile(&keyfile.key, &keyfile.salt, kdf::KEYFILE_HKDF_INFO)?;
            let spec = KdfSpec::HkdfSha256 {
                salt: crypto::encode_b64(&keyfile.salt),
                info: kdf::KEYFILE_HKDF_INFO.to_string(),
            };
            let wrap = WrapV1::new_sealed(
                WrapType::Keyfile,
                spec,
                &crypto::wrap_dek(&keyfile_kek, &dek)?,
                created_at.clone(),
            );
            format::write_wrap(&self.data_dir, &wrap)?;
            maybe_crash("init.after_keyfile_wrap");
        }
        // meta.json LAST: its existence means "created" (§6.6 step 3).
        let meta = format::MetaV1::new(vault_id.clone(), created_at);
        format::write_meta(&self.data_dir, &meta)?;
        self.set_meta(meta);
        {
            let mut state = self.state.lock();
            state.vault = VaultState::Locked { lock_pending: true };
            state.throttle.record_success();
        }
        let recovery_code =
            crypto::format_grouped_hex(&hex::encode(recovery), crypto::VAULT_ID_HEX / 4);
        Ok(InitOutcome {
            vault_id,
            recovery_code,
        })
    }

    /// Try to unlock with one credential. On success creates a TTL or
    /// persistent session (persistent only when the keyring is available and
    /// `vault.persistSession=true`) and lazily clears `lockPending` when needed.
    pub fn unlock(&self, credential: &UnlockCredential) -> Result<UnlockOutcome> {
        self.verify_vault_permissions()?;
        let now = self.now();
        let (meta, lock_pending) = {
            let state = self.state.lock();
            if let Some(error) = &state.meta_error {
                return Err(error.clone());
            }
            let Some(meta) = state.meta.clone() else {
                return Err(not_initialized_error());
            };
            (meta, state.vault.lock_pending())
        };
        {
            let mut state = self.state.lock();
            if state.throttle.is_locked(now) {
                // Even a correct credential is rejected while locked out, with
                // an error indistinguishable from a wrong credential.
                return Err(credential_error());
            }
        }
        let wraps = format::read_wraps(&self.data_dir)?;
        let dek = match self.try_credentials(credential, &wraps) {
            Ok(dek) => dek,
            Err(error) => {
                if error.code == ErrorCode::Auth {
                    self.state.lock().throttle.record_failure(now);
                }
                return Err(error);
            }
        };
        // Decide the session; `persistSession` only works with a keyring.
        let keyring_status = self.probe_keyring();
        let mut persistent = self.config.persist_session && keyring_status.is_available();
        let mut expires_at = if persistent {
            None
        } else {
            Some(now + self.config.session_ttl())
        };
        if keyring_status.is_available()
            && !self.write_keyring_cache(&meta.vault_id, &dek, now, expires_at)
        {
            // Cache write failed: degrade truthfully to a process-local TTL
            // session and never claim persistence.
            persistent = false;
            expires_at = Some(now + self.config.session_ttl());
        }
        if lock_pending {
            // Clear the fail-closed marker only after a successful unlock; a
            // write failure leaves lockPending=true and no session.
            let state = VaultStateV1::new(false, format::rfc3339(now));
            if let Err(error) = format::write_vault_state(&self.data_dir, &state) {
                self.delete_keyring_cache_best_effort();
                return Err(error);
            }
        }
        let keyring_status = self.state.lock().keyring_status.clone();
        let session = VaultSession::new(dek, now, expires_at, persistent, keyring_status);
        {
            let mut state = self.state.lock();
            state.throttle.record_success();
            state.vault = VaultState::Unlocked(session);
        }
        Ok(UnlockOutcome {
            vault_id: meta.vault_id,
            expires_at: expires_at.map(format::rfc3339),
            persistent,
        })
    }

    /// Attempt every wrap of the credential's type until one unwraps the DEK.
    fn try_credentials(
        &self,
        credential: &UnlockCredential,
        wraps: &[WrapV1],
    ) -> Result<Zeroizing<[u8; KEY_BYTES]>> {
        match credential {
            UnlockCredential::Password(password) => {
                let candidates: Vec<&WrapV1> = wraps
                    .iter()
                    .filter(|wrap| wrap.wrap_type == WrapType::Password)
                    .collect();
                if candidates.is_empty() {
                    return Err(credential_error());
                }
                self.derivation.run(|| {
                    for wrap in candidates {
                        // Reader-side limits MUST be validated before deriving.
                        kdf::validate_kdf_spec(&wrap.kdf)?;
                        let params = kdf::Argon2idParams::from_spec(&wrap.kdf)?;
                        let kek = kdf::derive_argon2id(password, &params)?;
                        let wrapped = wrap.wrapped_dek()?;
                        if let Ok(dek) =
                            crypto::unwrap_dek(&kek, &wrapped.nonce, &wrapped.data, &wrapped.tag)
                        {
                            return Ok(dek);
                        }
                    }
                    Err(credential_error())
                })
            }
            UnlockCredential::RecoveryCode(code) => {
                let Some(bytes) = parse_hex_code(code, crypto::RECOVERY_BYTES * 2) else {
                    return Err(credential_error());
                };
                let mut recovery = [0u8; crypto::RECOVERY_BYTES];
                recovery.copy_from_slice(&bytes);
                let candidates: Vec<&WrapV1> = wraps
                    .iter()
                    .filter(|wrap| wrap.wrap_type == WrapType::Recovery)
                    .collect();
                for wrap in candidates {
                    kdf::validate_kdf_spec(&wrap.kdf)?;
                    let wrapped = wrap.wrapped_dek()?;
                    if let Ok(dek) =
                        crypto::unwrap_dek(&recovery, &wrapped.nonce, &wrapped.data, &wrapped.tag)
                    {
                        return Ok(dek);
                    }
                }
                Err(credential_error())
            }
            UnlockCredential::Keyfile(path) => {
                let keyfile = format::read_keyfile(path)?;
                let candidates: Vec<&WrapV1> = wraps
                    .iter()
                    .filter(|wrap| wrap.wrap_type == WrapType::Keyfile)
                    .collect();
                let kek = kdf::derive_keyfile(&keyfile.key, &keyfile.salt, kdf::KEYFILE_HKDF_INFO)?;
                for wrap in candidates {
                    kdf::validate_kdf_spec(&wrap.kdf)?;
                    let wrapped = wrap.wrapped_dek()?;
                    if let Ok(dek) =
                        crypto::unwrap_dek(&kek, &wrapped.nonce, &wrapped.data, &wrapped.tag)
                    {
                        return Ok(dek);
                    }
                }
                Err(credential_error())
            }
        }
    }

    /// `vault lock`: persist `lockPending=true` first, clear the DEK, delete the
    /// keyring cache, then persist `lockPending=false`. A keyring deletion
    /// failure returns `E_IO` and keeps `lockPending=true` forever-after.
    pub fn lock(&self) -> Result<LockOutcome> {
        self.verify_vault_permissions()?;
        let _mutation = self.mutation.lock();
        let now = self.now();
        {
            let state = self.state.lock();
            if let Some(error) = &state.meta_error {
                return Err(error.clone());
            }
            if state.meta.is_none() {
                return Err(not_initialized_error());
            }
        }
        // 1. Record the intent first; if this fails nothing is cleared.
        format::write_vault_state(
            &self.data_dir,
            &VaultStateV1::new(true, format::rfc3339(now)),
        )?;
        maybe_crash("lock.after_pending_write");
        // 2. Clear the in-memory DEK.
        let cache_written = {
            let mut state = self.state.lock();
            state.lock_generation = state.lock_generation.wrapping_add(1);
            state.vault = VaultState::Locked { lock_pending: true };
            state.cache_written
        };
        // 3. Delete the keyring cache; a failure keeps lockPending=true.
        let status = self.probe_keyring();
        if status.is_available() {
            if let Some(key) = self.data_dir_key.clone() {
                match self
                    .keyring
                    .delete(&keyring::cache_username(&key))
                {
                    Ok(()) => self.state.lock().cache_written = false,
                    Err(error) => {
                        return Err(GrainError::io_reason(
                            "keyring_delete_failed",
                            format!(
                                "删除钥匙串缓存失败，lockPending 保持 true（请手动重试 vault lock）：{}",
                                error.message
                            ),
                        ))
                    }
                }
            }
        } else if cache_written {
            // This process cached a DEK earlier but the keyring is now unusable:
            // deletion cannot be confirmed, so fail closed (`§6.6`).
            return Err(GrainError::io_reason(
                "keyring_delete_failed",
                "系统钥匙串不可用，无法确认缓存已删除；lockPending 保持 true",
            ));
        }
        // 4. Only now is the lock committed.
        format::write_vault_state(
            &self.data_dir,
            &VaultStateV1::new(false, format::rfc3339(now)),
        )?;
        self.state.lock().vault = VaultState::Locked {
            lock_pending: false,
        };
        Ok(LockOutcome { locked: true })
    }

    /// `vault passwd`: requires an unlocked session. A new salt/KEK/wrap is
    /// written first; only after it is committed are old password wraps removed.
    /// Entry ciphertext and the recovery/keyfile/agent wraps stay untouched.
    pub fn passwd(&self, new_password: &str) -> Result<()> {
        self.verify_vault_permissions()?;
        let assessment = password::check_password(new_password)?;
        let _ = assessment;
        let _mutation = self.mutation.lock();
        let now = self.now();
        let dek = {
            let mut state = self.state.lock();
            if let Some(error) = &state.meta_error {
                return Err(error.clone());
            }
            if state.meta.is_none() {
                return Err(not_initialized_error());
            }
            expire_session(&mut state, now);
            match state.vault.session() {
                Some(session) => session.dek_copy(),
                None => return Err(locked_error()),
            }
        };
        let wraps = format::read_wraps(&self.data_dir)?;
        let old_password_ids: Vec<String> = wraps
            .iter()
            .filter(|wrap| wrap.wrap_type == WrapType::Password)
            .map(|wrap| wrap.id.clone())
            .collect();
        let salt: [u8; crypto::SALT_BYTES] = crypto::random_array();
        let params = kdf::Argon2idParams::for_new_wrap(salt);
        let kek = self
            .derivation
            .run(|| kdf::derive_argon2id(new_password, &params))?;
        write_wrap(
            &self.data_dir,
            WrapType::Password,
            params.to_spec(),
            &kek,
            &dek,
            &format::rfc3339(now),
        )?;
        maybe_crash("passwd.after_new_wrap");
        // The new wrap is committed; deleting the old ones cannot lock the user
        // out if it is interrupted (both passwords remain usable).
        let mut first_error: Option<GrainError> = None;
        for id in old_password_ids {
            if let Err(error) = format::delete_wrap(&self.data_dir, &id) {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if let Some(error) = first_error {
            return Err(GrainError::io_reason(
                "vault_wrap_delete",
                format!(
                    "新密码已保存，但删除旧密码 wrap 失败（新旧密码暂时都可用）：{}",
                    error.message
                ),
            ));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // keyring helpers
    // -----------------------------------------------------------------------

    /// Lazily probe the keyring once per process and cache the truthful result.
    fn probe_keyring(&self) -> KeyringStatus {
        if self.data_dir_key.is_none() {
            let mut state = self.state.lock();
            state.keyring_status = KeyringStatus::unavailable(Some(format::rfc3339(self.now())));
            return state.keyring_status.clone();
        }
        {
            let state = self.state.lock();
            if state.keyring_status.is_probed() {
                return state.keyring_status.clone();
            }
        }
        let outcome = self.keyring.probe();
        let last_probe_at = Some(format::rfc3339(self.now()));
        let status = match outcome {
            keyring::ProbeOutcome::Available => KeyringStatus::available(last_probe_at),
            keyring::ProbeOutcome::Unavailable(_) => KeyringStatus::unavailable(last_probe_at),
        };
        let mut state = self.state.lock();
        state.keyring_status = status.clone();
        status
    }

    fn write_keyring_cache(
        &self,
        vault_id: &str,
        dek: &[u8; KEY_BYTES],
        unlocked_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> bool {
        let Some(key) = self.data_dir_key.clone() else {
            return false;
        };
        let cached = CachedSessionV1::new(vault_id, dek, unlocked_at, expires_at);
        let Ok(bytes) = cached.encode() else {
            return false;
        };
        match self.keyring.set(&keyring::cache_username(&key), &bytes) {
            Ok(()) => {
                self.state.lock().cache_written = true;
                true
            }
            Err(_) => {
                let mut state = self.state.lock();
                state.keyring_status =
                    KeyringStatus::unavailable(Some(format::rfc3339(self.now())));
                false
            }
        }
    }

    fn delete_keyring_cache_best_effort(&self) {
        if let Some(key) = self.data_dir_key.clone() {
            if self.keyring.delete(&keyring::cache_username(&key)).is_ok() {
                self.state.lock().cache_written = false;
            }
        }
    }

    /// Lazily restore a cached session (first secrets access only; never at
    /// startup and never while `lockPending=true`).
    fn restore_cached_session(&self) -> Result<Option<Zeroizing<[u8; KEY_BYTES]>>> {
        let now = self.now();
        let (vault_id, lock_pending, generation) = {
            let state = self.state.lock();
            if let Some(error) = &state.meta_error {
                return Err(error.clone());
            }
            let Some(meta) = &state.meta else {
                return Ok(None);
            };
            (
                meta.vault_id.clone(),
                state.vault.lock_pending(),
                state.lock_generation,
            )
        };
        if lock_pending {
            return Ok(None);
        }
        if !self.probe_keyring().is_available() {
            return Ok(None);
        }
        let Some(key) = self.data_dir_key.clone() else {
            return Ok(None);
        };
        let cached = match self.keyring.get(&keyring::cache_username(&key)) {
            Ok(Some(bytes)) => match CachedSessionV1::decode(&bytes) {
                Ok(cached) => cached,
                Err(_) => {
                    let _ = self.keyring.delete(&keyring::cache_username(&key));
                    return Ok(None);
                }
            },
            Ok(None) => return Ok(None),
            Err(_) => {
                let mut state = self.state.lock();
                state.keyring_status = KeyringStatus::unavailable(Some(format::rfc3339(now)));
                return Ok(None);
            }
        };
        // Never use a cached DEK of a replaced vault (`§6.6`).
        if cached.vault_id != vault_id {
            let _ = self.keyring.delete(&keyring::cache_username(&key));
            return Ok(None);
        }
        let expires_at = match cached.expires_at() {
            Ok(expires_at) => expires_at,
            Err(_) => {
                let _ = self.keyring.delete(&keyring::cache_username(&key));
                return Ok(None);
            }
        };
        if let Some(expires_at) = expires_at {
            if now >= expires_at {
                let _ = self.keyring.delete(&keyring::cache_username(&key));
                return Ok(None);
            }
        }
        let Ok(dek) = cached.decode_dek() else {
            return Ok(None);
        };
        let unlocked_at = cached.unlocked_at().unwrap_or(now);
        let persistent = expires_at.is_none();
        let mut state = self.state.lock();
        // A lock / TTL expiry / shutdown that happened while the cache was being
        // read must win over this restore (fail closed): never resurrect the DEK.
        if state.lock_generation != generation || state.vault.lock_pending() {
            drop(state);
            let _ = self.keyring.delete(&keyring::cache_username(&key));
            return Ok(None);
        }
        let keyring_status = state.keyring_status.clone();
        let session = VaultSession::new(dek, unlocked_at, expires_at, persistent, keyring_status);
        state.cache_written = true;
        state.vault = VaultState::Unlocked(session);
        Ok(Some(
            state
                .vault
                .session()
                .map(VaultSession::dek_copy)
                .unwrap_or_else(|| Zeroizing::new([0u8; KEY_BYTES])),
        ))
    }

    /// DEK for a human-session credential: current session, else a lazy keyring
    /// restore; otherwise `E_AUTH`.
    fn resolve_human_dek(&self) -> Result<Zeroizing<[u8; KEY_BYTES]>> {
        let now = self.now();
        {
            let mut state = self.state.lock();
            if let Some(error) = &state.meta_error {
                return Err(error.clone());
            }
            expire_session(&mut state, now);
            if let Some(session) = state.vault.session() {
                return Ok(session.dek_copy());
            }
            if state.meta.is_none() {
                return Err(not_initialized_error());
            }
        }
        if self.restore_cached_session()?.is_none() {
            return Err(locked_error());
        }
        let state = self.state.lock();
        state
            .vault
            .session()
            .map(VaultSession::dek_copy)
            .ok_or_else(locked_error)
    }

    // -----------------------------------------------------------------------
    // Entry primitives (for p1-secrets-agent)
    // -----------------------------------------------------------------------

    fn vault_id(&self) -> Result<String> {
        self.require_meta().map(|meta| meta.vault_id)
    }

    /// Resolve the DEK for a credential and check the entry path.
    fn resolve_entry_context(
        &self,
        credential: &Credential,
        rel_path: &str,
    ) -> Result<(Zeroizing<[u8; KEY_BYTES]>, String, String)> {
        self.verify_vault_permissions()?;
        let dek = match credential {
            Credential::HumanSession => self.resolve_human_dek()?,
            Credential::AgentKey(key) => {
                let now = self.now();
                let mut state = self.state.lock();
                let identity: AgentIdentity =
                    agent::verify_agent(key, self.agent_store()?, &mut state.agent_throttle, now)?;
                identity.dek
            }
        };
        let normalized = normalize_entry_path(rel_path)?;
        verify_entry_containment(self.data_dir.root(), &normalized)?;
        let vault_id = self.vault_id()?;
        Ok((dek, normalized, vault_id))
    }

    /// Encrypt an entry payload. Returns the block for the entry-file writer;
    /// renaming requires [`crypto::reseal_entry`] (decrypt + re-encrypt).
    pub fn seal_entry(
        &self,
        credential: &Credential,
        rel_path: &str,
        payload: &SecretPayload,
    ) -> Result<SecretBlock> {
        let (dek, normalized, vault_id) = self.resolve_entry_context(credential, rel_path)?;
        crypto::seal_entry(&dek, &vault_id, &normalized, payload)
    }

    /// Read one entry file, verify its `grain-secret` block and decrypt the
    /// payload under the AAD of `rel_path`.
    pub fn open_entry(&self, credential: &Credential, rel_path: &str) -> Result<SecretPayload> {
        let (dek, normalized, vault_id) = self.resolve_entry_context(credential, rel_path)?;
        let path = self.data_dir.absolute(&normalized);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(GrainError::not_found(format!(
                    "密码条目不存在：{normalized}"
                )))
            }
            Err(error) => {
                return Err(GrainError::io_reason(
                    "secret_read",
                    format!("读取密码条目失败 {}：{error}", path.display()),
                ))
            }
        };
        let encoded = crypto::block_from_entry_bytes(&bytes)?;
        let block = encoded.to_block()?;
        crypto::open_entry(&dek, &vault_id, &normalized, &block)
    }

    /// Decrypt a `grain-secret` block that the caller already read from the
    /// **authoritative object** (not from the working-tree file). `p1-secrets-agent`
    /// uses this instead of [`Self::open_entry`] so the read source is the
    /// authority/object path (`§5.5`), never a `secrets/*.md` disk read.
    pub fn open_entry_block(
        &self,
        credential: &Credential,
        rel_path: &str,
        block: &SecretBlock,
    ) -> Result<SecretPayload> {
        let (dek, normalized, vault_id) = self.resolve_entry_context(credential, rel_path)?;
        crypto::open_entry(&dek, &vault_id, &normalized, block)
    }

    // -----------------------------------------------------------------------
    // Agent credentials
    // -----------------------------------------------------------------------

    /// `vault agent create`: requires an unlocked session.
    pub fn agent_create(&self, label: &str) -> Result<CreatedAgent> {
        self.verify_vault_permissions()?;
        let _mutation = self.mutation.lock();
        let now = self.now();
        let dek = {
            let mut state = self.state.lock();
            if let Some(error) = &state.meta_error {
                return Err(error.clone());
            }
            if state.meta.is_none() {
                return Err(not_initialized_error());
            }
            expire_session(&mut state, now);
            match state.vault.session() {
                Some(session) => session.dek_copy(),
                None => return Err(locked_error()),
            }
        };
        self.agent_store()?.create(&dek, label, now)
    }

    /// `vault agent list`: no unlock needed, read-only.
    pub fn agent_list(&self) -> Result<AgentList> {
        Ok(AgentList {
            agents: self.agent_store()?.list()?,
        })
    }

    /// `vault agent revoke`: remove the material so the code stops working
    /// immediately.
    pub fn agent_revoke(&self, label: &str) -> Result<RevokedAgent> {
        self.verify_vault_permissions()?;
        let _mutation = self.mutation.lock();
        self.agent_store()?.revoke(label)
    }

    /// Verify an agent authorization code without creating a session.
    pub fn agent_verify(&self, key: &str) -> Result<AgentIdentity> {
        self.verify_vault_permissions()?;
        let now = self.now();
        let mut state = self.state.lock();
        let store = self.agent_store()?;
        agent::verify_agent(key, store, &mut state.agent_throttle, now)
    }

    /// Clear the in-memory DEK on daemon shutdown; the keyring cache is
    /// intentionally **not** deleted (`§4.3`, design D12).
    pub fn shutdown(&self) {
        let mut state = self.state.lock();
        let lock_pending = state.vault.lock_pending();
        state.lock_generation = state.lock_generation.wrapping_add(1);
        // Replacing the state drops the `VaultSession`, whose `Zeroizing` DEK is
        // wiped on drop.
        state.vault = VaultState::Locked { lock_pending };
    }
}

fn expire_session(state: &mut ManagerState, now: DateTime<Utc>) {
    let expired = match &state.vault {
        VaultState::Unlocked(session) => session.is_expired(now),
        _ => false,
    };
    if expired {
        state.lock_generation = state.lock_generation.wrapping_add(1);
        state.vault = VaultState::Locked {
            lock_pending: false,
        };
    }
}

fn write_wrap(
    data_dir: &DataDir,
    wrap_type: WrapType,
    kdf: KdfSpec,
    kek: &[u8; KEY_BYTES],
    dek: &[u8; KEY_BYTES],
    created_at: &str,
) -> Result<()> {
    let wrapped = crypto::wrap_dek(kek, dek)?;
    let wrap = WrapV1::new_sealed(wrap_type, kdf, &wrapped, created_at.to_string());
    format::write_wrap(data_dir, &wrap)
}

// ---------------------------------------------------------------------------
// Test-only helpers
// ---------------------------------------------------------------------------

#[cfg(test)]
impl VaultManager {
    /// Write an additional password wrap for the current DEK without deleting
    /// the old one — simulates a crash between "new wrap written" and "old wrap
    /// deleted" during `passwd`.
    fn write_extra_password_wrap_for_test(&self, password: &str) -> Result<()> {
        let dek = {
            let mut state = self.state.lock();
            expire_session(&mut state, self.now());
            state
                .vault
                .session()
                .map(VaultSession::dek_copy)
                .ok_or_else(locked_error)?
        };
        let salt: [u8; crypto::SALT_BYTES] = crypto::random_array();
        let params = kdf::Argon2idParams::for_new_wrap(salt);
        let kek = self
            .derivation
            .run(|| kdf::derive_argon2id(password, &params))?;
        write_wrap(
            &self.data_dir,
            WrapType::Password,
            params.to_spec(),
            &kek,
            &dek,
            &format::rfc3339(self.now()),
        )
    }
}

/// Serializes tests that mutate process-wide vault env hooks (agent dir /
/// keyring backend); the hooks are read when a [VaultManager] is constructed.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests;
