//! System-keyring abstraction for the vault session cache (`docs/architecture.md`
//! §6.6, §8.4).
//!
//! The keyring is a **best-effort cache** for the DEK: it is probed with a
//! write-read-delete cycle (the caller bounds the probe with a 2-3 s timeout via
//! `spawn_blocking`; core is synchronous and does not depend on tokio), a cache
//! entry is written only when the probe succeeds, and a cached entry is only
//! honored when its `vaultId` matches the current vault and it has not expired.
//! When the keyring is unavailable only a process-local session exists; a
//! plaintext-file fallback is forbidden (`§6.6`, design D6).
//!
//! Cache entry JSON: `{v,vaultId,dek,unlockedAt,expiresAt}` (DEK base64).

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::error::{GrainError, Result};

use super::crypto::{self, decode_b64, encode_b64, is_hex, random_hex, KEY_BYTES, VAULT_ID_HEX};
use super::format::{parse_rfc3339, rfc3339};

/// Keyring service name (Windows Credential Manager target / Secret Service
/// service attribute).
pub const KEYRING_SERVICE: &str = "grain-vault";
/// Reason used when the system keyring is unavailable (`data.context.reason`).
pub const KEYRING_UNAVAILABLE_REASON: &str = "keyring_unavailable";
/// Cache entry version.
pub const CACHE_VERSION: u32 = 1;

/// Availability of the system keyring, reported truthfully in `vault status`
/// (`§7.7`: `available | unavailable | unprobed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyringState {
    Unprobed,
    Available,
    Unavailable,
}

/// `session.keyring` status shape (`§7.7`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyringStatus {
    pub state: KeyringState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_probe_at: Option<String>,
}

impl KeyringStatus {
    pub fn unprobed() -> Self {
        Self {
            state: KeyringState::Unprobed,
            last_probe_at: None,
        }
    }

    pub fn available(last_probe_at: Option<String>) -> Self {
        Self {
            state: KeyringState::Available,
            last_probe_at,
        }
    }

    pub fn unavailable(last_probe_at: Option<String>) -> Self {
        Self {
            state: KeyringState::Unavailable,
            last_probe_at,
        }
    }

    pub fn is_available(&self) -> bool {
        self.state == KeyringState::Available
    }

    pub fn is_probed(&self) -> bool {
        self.state != KeyringState::Unprobed
    }
}

/// Outcome of a keyring write-read-delete probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    Available,
    Unavailable(String),
}

impl ProbeOutcome {
    pub fn is_available(&self) -> bool {
        matches!(self, ProbeOutcome::Available)
    }
}

/// A cached unlocked session (`§6.6`). The DEK is only ever stored in the OS
/// credential store as base64; this type is the in-memory/round-trip form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedSessionV1 {
    pub v: u32,
    pub vault_id: String,
    /// base64 of the 32 B DEK.
    pub dek: String,
    pub unlocked_at: String,
    #[serde(default)]
    pub expires_at: Option<String>,
}

impl CachedSessionV1 {
    pub fn new(
        vault_id: &str,
        dek: &[u8; KEY_BYTES],
        unlocked_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> Self {
        Self {
            v: CACHE_VERSION,
            vault_id: vault_id.to_string(),
            dek: encode_b64(dek),
            unlocked_at: rfc3339(unlocked_at),
            expires_at: expires_at.map(rfc3339),
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        serde_json::to_vec(self)
            .map_err(|error| GrainError::io_reason("keyring_cache", error.to_string()))
    }

    /// Parse a cached entry. Any invalid/unsupported entry is reported as an
    /// error so the caller can discard (and optionally delete) it; the cache is
    /// never a source of truth.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let cached: Self =
            serde_json::from_slice(bytes).map_err(|_| GrainError::invalid("钥匙串缓存格式非法"))?;
        cached.validate()?;
        Ok(cached)
    }

    pub fn validate(&self) -> Result<()> {
        if self.v > CACHE_VERSION {
            return Err(GrainError::unsupported(format!(
                "钥匙串缓存版本 {} 不受支持",
                self.v
            )));
        }
        if self.v != CACHE_VERSION {
            return Err(GrainError::invalid_field(
                "v",
                format!("钥匙串缓存版本 {} 非法", self.v),
            ));
        }
        if !is_hex(&self.vault_id, VAULT_ID_HEX) {
            return Err(GrainError::invalid_field(
                "vaultId",
                format!("vaultId 必须是 {VAULT_ID_HEX} 个十六进制字符"),
            ));
        }
        decode_b64("dek", &self.dek, KEY_BYTES)?;
        parse_rfc3339("unlockedAt", &self.unlocked_at)?;
        if let Some(expires_at) = self.expires_at.as_deref() {
            parse_rfc3339("expiresAt", expires_at)?;
        }
        Ok(())
    }

    /// Decode the cached DEK.
    pub fn decode_dek(&self) -> Result<Zeroizing<[u8; KEY_BYTES]>> {
        let bytes = decode_b64("dek", &self.dek, KEY_BYTES)?;
        let mut dek = Zeroizing::new([0u8; KEY_BYTES]);
        dek.copy_from_slice(&bytes);
        Ok(dek)
    }

    pub fn unlocked_at(&self) -> Result<DateTime<Utc>> {
        parse_rfc3339("unlockedAt", &self.unlocked_at)
    }

    pub fn expires_at(&self) -> Result<Option<DateTime<Utc>>> {
        match self.expires_at.as_deref() {
            Some(value) => Ok(Some(parse_rfc3339("expiresAt", value)?)),
            None => Ok(None),
        }
    }

    /// Expired entries are discarded before use; `expires_at=None` never
    /// expires (persistent session).
    pub fn is_expired(&self, now: DateTime<Utc>) -> Result<bool> {
        Ok(match self.expires_at()? {
            Some(expires_at) => now >= expires_at,
            None => false,
        })
    }
}

/// Credential-store backend. Implementations must be safe to call from any
/// thread; the caller bounds blocking probes with a timeout on a blocking pool.
pub trait Backend: Send + Sync {
    /// Write-read-delete a random nonce to prove the store works.
    fn probe(&self) -> ProbeOutcome;
    /// Read a cached entry; `None` when absent.
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    /// Write a cached entry.
    fn set(&self, key: &str, value: &[u8]) -> Result<()>;
    /// Delete a cached entry (missing is not an error).
    fn delete(&self, key: &str) -> Result<()>;
}

/// Keyring username for a data directory: `dataDirKey` (32 hex, derived from
/// the real data-directory path) so entries are per data directory and do not
/// leak the path.
pub fn cache_username(data_dir_key: &str) -> String {
    format!("vault-{data_dir_key}")
}

fn keyring_error(operation: &str, error: impl std::fmt::Display) -> GrainError {
    GrainError::io_reason(
        KEYRING_UNAVAILABLE_REASON,
        format!("系统钥匙串{operation}失败：{error}"),
    )
}

fn keyring_entry(key: &str) -> Result<keyring::Entry> {
    if keyring::Entry::store_status().is_err() {
        return Err(GrainError::io_reason(
            KEYRING_UNAVAILABLE_REASON,
            "系统钥匙串不可用",
        ));
    }
    keyring::Entry::new(KEYRING_SERVICE, key).map_err(|error| {
        GrainError::io_reason(
            KEYRING_UNAVAILABLE_REASON,
            format!("系统钥匙串不可用：{error}"),
        )
    })
}

/// Real backend: Windows Credential Manager / Linux Secret Service backed by the
/// `keyring` crate. WSL/headless Linux without a Secret Service reports
/// unavailable; no other storage is ever used.
#[derive(Debug, Default)]
pub struct SystemBackend;

impl Backend for SystemBackend {
    fn probe(&self) -> ProbeOutcome {
        let key = format!("probe-{}", random_hex(8));
        let entry = match keyring::Entry::new(KEYRING_SERVICE, &key) {
            Ok(entry) => entry,
            Err(error) => return ProbeOutcome::Unavailable(error.to_string()),
        };
        let nonce: [u8; 16] = crypto::random_array();
        if let Err(error) = entry.set_secret(&nonce) {
            return ProbeOutcome::Unavailable(error.to_string());
        }
        let outcome = match entry.get_secret() {
            Ok(value) if value == nonce => ProbeOutcome::Available,
            Ok(_) => ProbeOutcome::Unavailable("读回内容不一致".to_string()),
            Err(error) => ProbeOutcome::Unavailable(error.to_string()),
        };
        let _ = entry.delete_credential();
        outcome
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let entry = keyring_entry(key)?;
        match entry.get_secret() {
            Ok(bytes) => Ok(Some(bytes)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(keyring_error("读取", error)),
        }
    }

    fn set(&self, key: &str, value: &[u8]) -> Result<()> {
        let entry = keyring_entry(key)?;
        entry
            .set_secret(value)
            .map_err(|error| keyring_error("写入", error))
    }

    fn delete(&self, key: &str) -> Result<()> {
        let entry = keyring_entry(key)?;
        match entry.delete_credential() {
            Ok(()) => Ok(()),
            // Deleting a missing entry is idempotent success.
            Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(keyring_error("删除", error)),
        }
    }
}

// ---------------------------------------------------------------------------
// Debug-build memory backend (test hook; never available in release builds)
// ---------------------------------------------------------------------------

/// Environment variable that selects the process-local in-memory keyring in
/// debug builds (`GRAIN_TEST_VAULT_KEYRING=memory`). It is a documented
/// `GRAIN_TEST_*` fault-injection hook (design D13) so daemon/CLI end-to-end
/// tests never touch the real OS keyring or user credentials; release builds
/// ignore it.
pub const KEYRING_TEST_ENV: &str = "GRAIN_TEST_VAULT_KEYRING";

#[cfg(debug_assertions)]
mod memory {
    use super::*;
    use std::sync::LazyLock;

    #[derive(Debug, Default)]
    struct MemoryKeyring {
        entries: BTreeMap<String, Vec<u8>>,
        probe_calls: u64,
    }

    static STORE: LazyLock<Mutex<MemoryKeyring>> =
        LazyLock::new(|| Mutex::new(MemoryKeyring::default()));

    /// Process-local keyring backend used only by debug-build tests.
    #[derive(Debug, Default)]
    pub struct MemoryBackend;

    impl Backend for MemoryBackend {
        fn probe(&self) -> ProbeOutcome {
            STORE.lock().probe_calls += 1;
            ProbeOutcome::Available
        }

        fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
            Ok(STORE.lock().entries.get(key).cloned())
        }

        fn set(&self, key: &str, value: &[u8]) -> Result<()> {
            STORE.lock().entries.insert(key.to_string(), value.to_vec());
            Ok(())
        }

        fn delete(&self, key: &str) -> Result<()> {
            STORE.lock().entries.remove(key);
            Ok(())
        }
    }

    pub fn enabled() -> bool {
        std::env::var(KEYRING_TEST_ENV)
            .map(|value| value == "memory")
            .unwrap_or(false)
    }

    pub fn backend() -> Arc<dyn Backend> {
        Arc::new(MemoryBackend)
    }

    pub fn probe_calls() -> u64 {
        STORE.lock().probe_calls
    }

    pub fn entry(key: &str) -> Option<Vec<u8>> {
        STORE.lock().entries.get(key).cloned()
    }

    pub fn entry_count() -> usize {
        STORE.lock().entries.len()
    }

    pub fn clear() {
        let mut store = STORE.lock();
        store.entries.clear();
        store.probe_calls = 0;
    }
}

/// The debug-build in-memory test keyring when `GRAIN_TEST_VAULT_KEYRING=memory`
/// is set; `None` in release builds (and when the hook is off).
pub fn test_memory_backend() -> Option<Arc<dyn Backend>> {
    #[cfg(debug_assertions)]
    {
        if memory::enabled() {
            return Some(memory::backend());
        }
    }
    None
}

/// Debug-build test helpers for the in-memory keyring (no-ops in release).
#[cfg(debug_assertions)]
pub use memory::{
    clear as test_memory_clear, enabled as test_memory_enabled, entry as test_memory_entry,
    entry_count as test_memory_entry_count, probe_calls as test_memory_probe_calls,
};

// ---------------------------------------------------------------------------
// Fake backend for tests
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct FakeState {
    available: bool,
    probe_fails: bool,
    set_fails: bool,
    delete_fails: bool,
    probe_calls: u64,
    entries: BTreeMap<String, Vec<u8>>,
}

/// In-memory [`Backend`] for tests: configurable availability and failures.
#[derive(Debug, Clone)]
pub struct FakeBackend {
    state: Arc<Mutex<FakeState>>,
}

impl FakeBackend {
    /// A working keyring.
    pub fn available() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState {
                available: true,
                probe_fails: false,
                set_fails: false,
                delete_fails: false,
                probe_calls: 0,
                entries: BTreeMap::new(),
            })),
        }
    }

    /// A keyring that is not usable at all (WSL/headless Linux).
    pub fn unavailable() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState {
                available: false,
                probe_fails: false,
                set_fails: false,
                delete_fails: false,
                probe_calls: 0,
                entries: BTreeMap::new(),
            })),
        }
    }

    pub fn set_available(&self, available: bool) {
        self.state.lock().available = available;
    }

    pub fn set_probe_fails(&self, fails: bool) {
        self.state.lock().probe_fails = fails;
    }

    pub fn set_set_fails(&self, fails: bool) {
        self.state.lock().set_fails = fails;
    }

    pub fn set_delete_fails(&self, fails: bool) {
        self.state.lock().delete_fails = fails;
    }

    pub fn probe_calls(&self) -> u64 {
        self.state.lock().probe_calls
    }

    pub fn entry_count(&self) -> usize {
        self.state.lock().entries.len()
    }

    pub fn entry(&self, key: &str) -> Option<Vec<u8>> {
        self.state.lock().entries.get(key).cloned()
    }

    pub fn put_entry(&self, key: &str, value: Vec<u8>) {
        self.state.lock().entries.insert(key.to_string(), value);
    }

    pub fn remove_entry(&self, key: &str) {
        self.state.lock().entries.remove(key);
    }
}

impl Backend for FakeBackend {
    fn probe(&self) -> ProbeOutcome {
        let mut state = self.state.lock();
        state.probe_calls += 1;
        if state.available && !state.probe_fails {
            ProbeOutcome::Available
        } else {
            ProbeOutcome::Unavailable("fake keyring unavailable".to_string())
        }
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let state = self.state.lock();
        if !state.available {
            return Err(keyring_error("读取", "fake keyring unavailable"));
        }
        Ok(state.entries.get(key).cloned())
    }

    fn set(&self, key: &str, value: &[u8]) -> Result<()> {
        let mut state = self.state.lock();
        if !state.available || state.set_fails {
            return Err(keyring_error("写入", "fake keyring unavailable"));
        }
        state.entries.insert(key.to_string(), value.to_vec());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        let mut state = self.state.lock();
        if !state.available {
            return Err(keyring_error("删除", "fake keyring unavailable"));
        }
        if state.delete_fails {
            return Err(keyring_error("删除", "fake delete injected failure"));
        }
        state.entries.remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    fn cached() -> CachedSessionV1 {
        CachedSessionV1::new(
            &"ab".repeat(16),
            &[7u8; KEY_BYTES],
            "2026-12-06T10:00:00.000Z".parse().unwrap(),
            Some("2026-12-06T10:10:00.000Z".parse().unwrap()),
        )
    }

    #[test]
    fn fake_backend_available_round_trips_and_probes() {
        let backend = FakeBackend::available();
        assert!(backend.probe().is_available());
        assert_eq!(backend.probe_calls(), 1);
        assert_eq!(backend.get("k").unwrap(), None);
        backend.set("k", b"value").unwrap();
        assert_eq!(backend.get("k").unwrap(), Some(b"value".to_vec()));
        backend.delete("k").unwrap();
        assert_eq!(backend.get("k").unwrap(), None);
        // Deleting a missing entry is idempotent.
        backend.delete("k").unwrap();
    }

    #[test]
    fn fake_backend_unavailable_degrades_without_panicking() {
        let backend = FakeBackend::unavailable();
        assert!(!backend.probe().is_available());
        let error = backend.get("k").unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some(KEYRING_UNAVAILABLE_REASON));
        assert!(backend.set("k", b"value").is_err());
        assert!(backend.delete("k").is_err());
        assert_eq!(backend.entry_count(), 0);
    }

    #[test]
    fn fake_backend_fault_injection_is_configurable() {
        let backend = FakeBackend::available();
        backend.set_probe_fails(true);
        assert!(!backend.probe().is_available());
        backend.set_probe_fails(false);
        backend.set_set_fails(true);
        assert!(backend.set("k", b"v").is_err());
        backend.set_set_fails(false);
        backend.set("k", b"v").unwrap();
        backend.set_delete_fails(true);
        let error = backend.delete("k").unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(backend.entry("k"), Some(b"v".to_vec()));
        backend.set_delete_fails(false);
        backend.delete("k").unwrap();
    }

    #[test]
    fn cached_session_round_trips_and_validates() {
        let entry = cached();
        let bytes = entry.encode().unwrap();
        let decoded = CachedSessionV1::decode(&bytes).unwrap();
        assert_eq!(decoded, entry);
        assert_eq!(*decoded.decode_dek().unwrap(), [7u8; KEY_BYTES]);
        assert!(!decoded
            .is_expired("2026-12-06T10:05:00.000Z".parse().unwrap())
            .unwrap());
        assert!(decoded
            .is_expired("2026-12-06T10:10:00.000Z".parse().unwrap())
            .unwrap());

        // Future version is unsupported (the caller discards it).
        let mut value = serde_json::to_value(&entry).unwrap();
        value["v"] = serde_json::json!(2);
        assert_eq!(
            CachedSessionV1::decode(&serde_json::to_vec(&value).unwrap())
                .unwrap_err()
                .code,
            ErrorCode::Unsupported
        );
        // A different vaultId is structurally valid; the caller compares it.
        let mut other = entry.clone();
        other.vault_id = "cd".repeat(16);
        assert!(other.validate().is_ok());
        // Malformed entries are invalid.
        let mut broken = entry.clone();
        broken.dek = encode_b64(&[0u8; 8]);
        assert_eq!(broken.validate().unwrap_err().code, ErrorCode::Invalid);
        assert!(CachedSessionV1::decode(b"not json").is_err());
    }

    #[test]
    fn cache_username_is_scoped_by_data_dir_key() {
        let key = "ab".repeat(16);
        assert_eq!(cache_username(&key), format!("vault-{key}"));
        assert_ne!(cache_username(&key), cache_username(&"cd".repeat(16)));
    }

    /// Real OS keyring probe + write-read-delete round trip (Windows Credential
    /// Manager / Linux Secret Service). `#[ignore]` so normal test runs never
    /// touch the real credential store; the P1 evidence scripts run it
    /// explicitly (`-- --ignored`) and parse the `KEYRING_PROBE_JSON` line.
    #[test]
    #[ignore = "touches the real OS keyring; run explicitly for P1 evidence"]
    fn system_backend_real_probe_evidence() {
        let backend = SystemBackend;
        let availability = backend.probe();
        let mut set_ok = false;
        let mut read_ok = false;
        let mut delete_ok = false;
        let mut cleanup_ok = false;
        if availability.is_available() {
            let key = format!("evidence-{}", random_hex(8));
            set_ok = backend.set(&key, b"grain-probe").is_ok();
            read_ok = matches!(backend.get(&key), Ok(Some(value)) if value == b"grain-probe");
            delete_ok = backend.delete(&key).is_ok();
            cleanup_ok = matches!(backend.get(&key), Ok(None));
        }
        // Machine-readable evidence line; never contains secret material.
        println!(
            "KEYRING_PROBE_JSON {}",
            serde_json::json!({
                "os": std::env::consts::OS,
                "available": availability.is_available(),
                "outcome": match &availability {
                    ProbeOutcome::Available => "available".to_string(),
                    ProbeOutcome::Unavailable(reason) => format!("unavailable: {reason}"),
                },
                "writeOk": set_ok,
                "readOk": read_ok,
                "deleteOk": delete_ok,
                "cleanupOk": cleanup_ok,
            })
        );
        // On Windows the Credential Manager is expected to work in this REP; on
        // headless/WSL Linux unavailability is the documented degradation path.
        #[cfg(windows)]
        assert!(
            availability.is_available(),
            "Windows Credential Manager unavailable"
        );
        #[cfg(windows)]
        assert!(set_ok && read_ok && delete_ok && cleanup_ok);
    }
}
