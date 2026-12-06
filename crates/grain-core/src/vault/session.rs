//! Session state machine, TTL and failure throttling for the vault
//! (`docs/architecture.md` §6.6, §8.4; design D5/D7).
//!
//! * `NoVault | Locked { lock_pending } | Unlocked(session)`;
//! * a session holds the DEK in [`zeroize::Zeroizing`], expires at
//!   `unlock instant + vault.sessionTtlSeconds` and **never renews on access**;
//! * `vault.persistSession=true` plus an available keyring creates a
//!   non-expiring session (`expires_at = None`);
//! * failure counters live only in memory (restart clears them) and produce a
//!   time-based lockout; a correct credential is still rejected while locked.

use std::collections::HashMap;
use std::fmt;

use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::crypto::KEY_BYTES;
use super::format::rfc3339;
use super::keyring::KeyringStatus;

/// Time source, injectable for tests (TTL / lockout windows).
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

/// Wall-clock implementation.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Manually advanced clock for tests.
#[derive(Debug)]
pub struct ManualClock {
    now: Mutex<DateTime<Utc>>,
}

impl ManualClock {
    pub fn new(now: DateTime<Utc>) -> Self {
        Self {
            now: Mutex::new(now),
        }
    }

    pub fn advance_seconds(&self, seconds: i64) {
        let mut now = self.now.lock();
        *now += Duration::seconds(seconds);
    }

    pub fn set(&self, value: DateTime<Utc>) {
        *self.now.lock() = value;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock()
    }
}

/// An unlocked vault session. The DEK never leaves the process and is zeroized
/// on drop; `Debug` never prints it.
pub struct VaultSession {
    dek: Zeroizing<[u8; KEY_BYTES]>,
    unlocked_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    persistent: bool,
    keyring: KeyringStatus,
}

impl VaultSession {
    pub fn new(
        dek: Zeroizing<[u8; KEY_BYTES]>,
        unlocked_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
        persistent: bool,
        keyring: KeyringStatus,
    ) -> Self {
        Self {
            dek,
            unlocked_at,
            expires_at,
            persistent,
            keyring,
        }
    }

    pub fn dek(&self) -> &[u8; KEY_BYTES] {
        &self.dek
    }

    /// Copy the DEK for a short operation; the copy is zeroized on drop.
    pub fn dek_copy(&self) -> Zeroizing<[u8; KEY_BYTES]> {
        Zeroizing::new(*self.dek)
    }

    pub fn unlocked_at(&self) -> DateTime<Utc> {
        self.unlocked_at
    }

    pub fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.expires_at
    }

    pub fn persistent(&self) -> bool {
        self.persistent
    }

    pub fn keyring_status(&self) -> &KeyringStatus {
        &self.keyring
    }

    /// Sessions with `expires_at = None` never expire (persistent mode).
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        match self.expires_at {
            Some(expires_at) => now >= expires_at,
            None => false,
        }
    }

    /// `session` JSON shape (`§7.7`).
    pub fn status(&self) -> SessionStatus {
        SessionStatus {
            expires_at: self.expires_at.map(rfc3339),
            persistent: self.persistent,
            keyring: Some(self.keyring.clone()),
        }
    }
}

impl fmt::Debug for VaultSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VaultSession")
            .field("unlocked_at", &self.unlocked_at)
            .field("expires_at", &self.expires_at)
            .field("persistent", &self.persistent)
            .field("keyring", &self.keyring)
            .field("dek", &"<redacted>")
            .finish()
    }
}

/// `vault status` session object (`§7.7`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatus {
    /// `null` for a persistent (non-expiring) session.
    pub expires_at: Option<String>,
    pub persistent: bool,
    /// `null` or `{state,lastProbeAt?}`.
    pub keyring: Option<KeyringStatus>,
}

/// Vault state machine (design D5). Not persisted: `vault-state.json` only
/// stores `lockPending`.
#[derive(Debug)]
pub enum VaultState {
    /// No `meta.json` exists (`vault status` reports `exists=false`).
    NoVault,
    /// A vault exists but no DEK is in memory.
    Locked { lock_pending: bool },
    /// A session holds the DEK.
    Unlocked(VaultSession),
}

impl VaultState {
    pub fn lock_pending(&self) -> bool {
        match self {
            VaultState::Locked { lock_pending } => *lock_pending,
            VaultState::Unlocked(_) => false,
            VaultState::NoVault => true,
        }
    }

    pub fn is_locked(&self) -> bool {
        !matches!(self, VaultState::Unlocked(_))
    }

    pub fn session(&self) -> Option<&VaultSession> {
        match self {
            VaultState::Unlocked(session) => Some(session),
            _ => None,
        }
    }

    pub fn session_mut(&mut self) -> Option<&mut VaultSession> {
        match self {
            VaultState::Unlocked(session) => Some(session),
            _ => None,
        }
    }
}

/// In-memory consecutive-failure throttle for human unlock credentials
/// (`§6.6`, design D7). Never persisted; a new instance starts at zero.
#[derive(Debug, Clone)]
pub struct FailureThrottle {
    max_attempts: u32,
    lock_seconds: u64,
    failures: u32,
    locked_until: Option<DateTime<Utc>>,
}

impl FailureThrottle {
    pub fn new(max_attempts: u32, lock_seconds: u64) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            lock_seconds: lock_seconds.max(1),
            failures: 0,
            locked_until: None,
        }
    }

    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    pub fn lock_seconds(&self) -> u64 {
        self.lock_seconds
    }

    /// True while the lockout window is active. An expired lockout clears the
    /// counter so the next attempt starts a fresh window.
    pub fn is_locked(&mut self, now: DateTime<Utc>) -> bool {
        match self.locked_until {
            Some(until) if now < until => true,
            Some(_) => {
                self.locked_until = None;
                self.failures = 0;
                false
            }
            None => false,
        }
    }

    /// Remaining lockout time in seconds (0 when not locked).
    pub fn retry_after_seconds(&mut self, now: DateTime<Utc>) -> u64 {
        if !self.is_locked(now) {
            return 0;
        }
        self.locked_until
            .map(|until| {
                let remaining = until - now;
                if remaining.num_seconds() > 0 {
                    remaining.num_seconds() as u64
                } else {
                    1
                }
            })
            .unwrap_or(0)
    }

    /// Record one failed credential attempt; reaching the limit starts the
    /// lockout window.
    pub fn record_failure(&mut self, now: DateTime<Utc>) {
        if self.is_locked(now) {
            return;
        }
        self.failures = self.failures.saturating_add(1);
        if self.failures >= self.max_attempts {
            self.locked_until = Some(now + Duration::seconds(self.lock_seconds as i64));
        }
    }

    /// A successful unlock clears both the counter and any lockout.
    pub fn record_success(&mut self) {
        self.failures = 0;
        self.locked_until = None;
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.failures
    }
}

/// Per-label agent failure throttle (`§6.6`, design D7). Unknown fingerprints
/// never create a bucket; a locked label must not affect other labels.
#[derive(Debug)]
pub struct AgentThrottle {
    max_failures: u32,
    lock_seconds: u64,
    buckets: HashMap<String, FailureThrottle>,
}

impl AgentThrottle {
    pub fn new(max_failures: u32, lock_seconds: u64) -> Self {
        Self {
            max_failures: max_failures.max(1),
            lock_seconds: lock_seconds.max(1),
            buckets: HashMap::new(),
        }
    }

    pub fn is_locked(&mut self, label: &str, now: DateTime<Utc>) -> bool {
        match self.buckets.get_mut(label) {
            Some(throttle) => throttle.is_locked(now),
            None => false,
        }
    }

    pub fn record_failure(&mut self, label: &str, now: DateTime<Utc>) {
        let max_failures = self.max_failures;
        let lock_seconds = self.lock_seconds;
        self.buckets
            .entry(label.to_string())
            .or_insert_with(|| FailureThrottle::new(max_failures, lock_seconds))
            .record_failure(now);
    }

    pub fn record_success(&mut self, label: &str) {
        self.buckets.remove(label);
    }

    /// Test/observability helper: number of live per-label buckets.
    pub fn bucket_count(&self) -> usize {
        self.buckets.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::keyring::KeyringStatus;
    use std::sync::Arc;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-06T10:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::seconds(seconds)
    }

    fn session(expires_at: Option<DateTime<Utc>>, persistent: bool) -> VaultSession {
        VaultSession::new(
            Zeroizing::new([1u8; KEY_BYTES]),
            at(0),
            expires_at,
            persistent,
            KeyringStatus::available(Some("2026-12-06T10:00:00.000Z".to_string())),
        )
    }

    #[test]
    fn session_ttl_expires_and_persistent_session_does_not() {
        let ttl = session(Some(at(600)), false);
        assert!(!ttl.is_expired(at(599)));
        assert!(ttl.is_expired(at(600)));
        let persistent = session(None, true);
        assert!(!persistent.is_expired(at(86_400 * 365)));
        assert!(persistent.persistent());
        assert!(persistent.expires_at().is_none());
        let status = persistent.status();
        assert!(status.expires_at.is_none());
        assert!(status.persistent);
        assert_eq!(
            status.keyring.as_ref().map(|keyring| keyring.state),
            Some(super::super::keyring::KeyringState::Available)
        );
    }

    #[test]
    fn session_debug_never_prints_the_dek() {
        let text = format!("{:?}", session(Some(at(60)), false));
        assert!(text.contains("<redacted>"));
        assert!(!text.contains("1, 1, 1"));
    }

    #[test]
    fn failure_throttle_locks_after_the_configured_attempts() {
        let mut throttle = FailureThrottle::new(5, 60);
        for _ in 0..4 {
            assert!(!throttle.is_locked(at(0)));
            throttle.record_failure(at(0));
        }
        assert!(!throttle.is_locked(at(0)));
        throttle.record_failure(at(0));
        assert!(throttle.is_locked(at(0)));
        assert_eq!(throttle.retry_after_seconds(at(0)), 60);
        assert_eq!(throttle.retry_after_seconds(at(30)), 30);
        // Lockout expires after unlockLockSeconds and clears the counter.
        assert!(!throttle.is_locked(at(60)));
        assert_eq!(throttle.consecutive_failures(), 0);
        // A success clears an in-progress counter.
        throttle.record_failure(at(60));
        throttle.record_success();
        assert_eq!(throttle.consecutive_failures(), 0);
        assert!(!throttle.is_locked(at(60)));
        // A new instance starts clean (restart clears the counter).
        let mut fresh = FailureThrottle::new(5, 60);
        assert!(!fresh.is_locked(at(0)));
        assert_eq!(fresh.consecutive_failures(), 0);
    }

    #[test]
    fn agent_throttle_is_per_label_and_unknown_labels_have_no_bucket() {
        let mut throttle = AgentThrottle::new(3, 60);
        assert!(!throttle.is_locked("ci", at(0)));
        assert_eq!(throttle.bucket_count(), 0);
        for _ in 0..3 {
            throttle.record_failure("ci", at(0));
        }
        assert!(throttle.is_locked("ci", at(0)));
        assert_eq!(throttle.bucket_count(), 1);
        // Another label is unaffected (no bucket created by the check).
        assert!(!throttle.is_locked("laptop", at(0)));
        assert_eq!(throttle.bucket_count(), 1);
        // Lockout expires, then success removes the bucket.
        assert!(!throttle.is_locked("ci", at(60)));
        throttle.record_success("ci");
        assert_eq!(throttle.bucket_count(), 0);
    }

    #[test]
    fn manual_clock_drives_ttl_and_lockouts() {
        let clock = Arc::new(ManualClock::new(at(0)));
        let ttl = session(Some(at(60)), false);
        assert!(!ttl.is_expired(clock.now()));
        clock.advance_seconds(61);
        assert!(ttl.is_expired(clock.now()));
        let mut throttle = FailureThrottle::new(1, 10);
        throttle.record_failure(clock.now());
        assert!(throttle.is_locked(clock.now()));
        clock.advance_seconds(10);
        assert!(!throttle.is_locked(clock.now()));
    }
}
