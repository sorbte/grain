//! Vault domain tests: init/unlock/lock/passwd, sessions/throttling, keyring
//! fallback, agents, `vault list` and the entry primitives facade.
//!
//! Every test runs against `tempfile` data directories, a manual clock and a
//! fake keyring backend; no real user data or OS keyring is touched.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::json;

use super::*;
use crate::config::Settings;
use crate::constants::{LIST_LIMIT_DEFAULT, LIST_LIMIT_MAX};
use crate::error::GrainError;
use crate::vault::entry::EncodedSecretBlock;
use crate::vault::format::{self, KdfSpec, WrapType, WrapV1};
use crate::vault::keyring::{self, CachedSessionV1, FakeBackend, KeyringState};
use crate::vault::session::ManualClock;

fn time_zero() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-06T10:00:00.000Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn strong_password() -> &'static str {
    "Correct-Horse-Battery-Staple-9!"
}

fn settings_with(pairs: &[(&str, serde_json::Value)]) -> Settings {
    let mut settings = Settings::new();
    for (key, value) in pairs {
        settings.set(key, value.clone()).unwrap();
    }
    settings
}

struct Harness {
    _data_root: tempfile::TempDir,
    agent_root: tempfile::TempDir,
    data: DataDir,
    settings: Settings,
    clock: Arc<ManualClock>,
    keyring: Arc<FakeBackend>,
    manager: VaultManager,
}

impl Harness {
    fn new() -> Self {
        Self::with_options(Settings::new(), FakeBackend::available())
    }

    fn with_settings(settings: Settings) -> Self {
        Self::with_options(settings, FakeBackend::available())
    }

    fn with_options(settings: Settings, backend: FakeBackend) -> Self {
        let data_root = tempfile::tempdir().unwrap();
        let agent_root = tempfile::tempdir().unwrap();
        let data = DataDir::resolve_with(Some(data_root.path()), None, None).unwrap();
        let clock = Arc::new(ManualClock::new(time_zero()));
        let keyring = Arc::new(backend);
        let manager = VaultManager::open_with_options(
            &data,
            &settings,
            VaultOptions {
                clock: Some(clock.clone()),
                keyring: Some(keyring.clone()),
                agent_base_dir: Some(agent_root.path().to_path_buf()),
            },
        )
        .unwrap();
        Self {
            _data_root: data_root,
            agent_root,
            data,
            settings,
            clock,
            keyring,
            manager,
        }
    }

    /// Open a second manager over the same data directory (daemon restart).
    fn reopen(&self) -> VaultManager {
        VaultManager::open_with_options(
            &self.data,
            &self.settings,
            VaultOptions {
                clock: Some(self.clock.clone()),
                keyring: Some(self.keyring.clone()),
                agent_base_dir: Some(self.agent_root.path().to_path_buf()),
            },
        )
        .unwrap()
    }

    fn init(&self) -> InitOutcome {
        self.manager.init(strong_password(), None).unwrap()
    }

    fn unlock(&self) -> UnlockOutcome {
        self.manager
            .unlock(&UnlockCredential::password(strong_password()))
            .unwrap()
    }

    fn init_and_unlock(&self) -> (InitOutcome, UnlockOutcome) {
        let init = self.init();
        let unlock = self.unlock();
        (init, unlock)
    }
}

fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(relative, std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

fn write_entry_file(data: &DataDir, relative: &str, title: &str, block: &SecretBlock) {
    let encoded = EncodedSecretBlock::from_block(block);
    let content = format!(
        "---\ntitle: {title}\ncreated: 2026-12-06\nupdated: 2026-12-06\n---\n\n{}",
        encoded.to_markdown_block()
    );
    let path = data.absolute(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn payload() -> SecretPayload {
    SecretPayload::new(vec![
        crypto::SecretField::new("username", "alice"),
        crypto::SecretField::new("password", "hunter2"),
    ])
}

fn wraps_of_type(manager: &VaultManager, wrap_type: WrapType) -> Vec<WrapV1> {
    format::read_wraps(manager.data_dir())
        .unwrap()
        .into_iter()
        .filter(|wrap| wrap.wrap_type == wrap_type)
        .collect()
}

// ---------------------------------------------------------------------------
// Construction / status
// ---------------------------------------------------------------------------

#[test]
fn open_readonly_creates_nothing_and_reports_no_vault() {
    let harness = Harness::new();
    let status = harness.manager.status().unwrap();
    assert!(!status.exists);
    assert!(status.locked);
    assert!(status.vault_id.is_none());
    assert!(status.session.is_none());
    assert!(!harness.data.secrets_dir().exists());
    assert!(!harness.data.grain_dir().exists());
    assert!(snapshot(harness.data.root()).is_empty());
}

#[test]
fn status_reports_corrupt_metadata_as_io_without_overwriting() {
    let harness = Harness::new();
    harness.init();
    let meta_path = format::meta_path(&harness.data);
    let corrupt = b"{not json";
    std::fs::write(&meta_path, corrupt).unwrap();
    // Construction does not fail: the daemon must keep serving notes.
    let manager = harness.reopen();
    let error = manager.status().unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Io);
    assert_eq!(std::fs::read(&meta_path).unwrap(), corrupt);
    // Unlock also reports the corruption instead of pretending to work.
    assert_eq!(
        manager
            .unlock(&UnlockCredential::password(strong_password()))
            .unwrap_err()
            .code,
        crate::error::ErrorCode::Io
    );
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

#[test]
fn init_creates_exactly_one_vault_and_never_starts_a_session() {
    let harness = Harness::new();
    let outcome = harness.init();
    assert_eq!(outcome.vault_id.len(), 32);
    // Recovery code: 64 hex characters in 8 hyphenated groups.
    assert_eq!(outcome.recovery_code.chars().count(), 64 + 7);
    assert_eq!(outcome.recovery_code.matches('-').count(), 7);
    let groups: Vec<&str> = outcome.recovery_code.split('-').collect();
    assert_eq!(groups.len(), 8);
    assert!(groups.iter().all(|group| group.len() == 8));

    let status = harness.manager.status().unwrap();
    assert!(status.exists);
    assert!(status.locked);
    assert_eq!(status.vault_id.as_deref(), Some(outcome.vault_id.as_str()));
    assert!(status.session.is_none());

    let wraps = format::read_wraps(&harness.data).unwrap();
    assert_eq!(wraps.len(), 2);
    assert_eq!(
        wraps
            .iter()
            .filter(|wrap| wrap.wrap_type == WrapType::Password)
            .count(),
        1
    );
    assert_eq!(
        wraps
            .iter()
            .filter(|wrap| wrap.wrap_type == WrapType::Recovery)
            .count(),
        1
    );
    assert_eq!(
        format::read_meta(&harness.data).unwrap().unwrap().vault_id,
        outcome.vault_id
    );
    // The recovery code never appears in any vault file.
    let hex = crypto::normalize_hex_input(&outcome.recovery_code);
    for bytes in snapshot(harness.data.root()).values() {
        assert!(!String::from_utf8_lossy(bytes).contains(&hex));
    }
}

#[test]
fn init_is_conflict_and_never_overwrites() {
    let harness = Harness::new();
    harness.init();
    let before = snapshot(harness.data.root());
    let error = harness.manager.init(strong_password(), None).unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Conflict);
    assert_eq!(snapshot(harness.data.root()), before);
}

#[test]
fn init_rejects_short_and_weak_passwords_without_writing() {
    for password in ["short", "Password1234", "111111111111"] {
        let harness = Harness::new();
        let error = harness.manager.init(password, None).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Invalid, "{password}");
        assert!(!harness.data.secrets_dir().exists(), "{password}");
        assert!(snapshot(harness.data.root()).is_empty(), "{password}");
        assert!(!harness.manager.status().unwrap().exists);
    }
}

#[test]
fn init_retry_after_residual_wraps_ignores_the_stale_dek() {
    let harness = Harness::new();
    // Simulate a crash after writing wraps but before meta.json: a stale wrap
    // exists with a DEK that no valid credential can unwrap.
    format::ensure_vault_dirs(&harness.data).unwrap();
    let stale_dek = [0x42u8; crypto::KEY_BYTES];
    let stale_kek = [0x24u8; crypto::KEY_BYTES];
    let stale = WrapV1::new_sealed(
        WrapType::Recovery,
        KdfSpec::Raw,
        &crypto::wrap_dek(&stale_kek, &stale_dek).unwrap(),
        "2026-12-06T09:00:00.000Z".to_string(),
    );
    format::write_wrap(&harness.data, &stale).unwrap();
    let outcome = harness.init();
    let wraps = format::read_wraps(&harness.data).unwrap();
    assert!(wraps.iter().all(|wrap| wrap.id != stale.id));
    // The real password unlocks a vault with the fresh DEK.
    harness.unlock();
    let block = harness
        .manager
        .seal_entry(&Credential::HumanSession, "secrets/github.md", &payload())
        .unwrap();
    let opened = harness
        .manager
        .open_entry_from_block_for_test(&Credential::HumanSession, "secrets/github.md", &block)
        .unwrap();
    assert_eq!(opened, payload());
    assert_eq!(outcome.vault_id.len(), 32);
}

// ---------------------------------------------------------------------------
// unlock
// ---------------------------------------------------------------------------

#[test]
fn unlock_missing_vault_is_not_found_and_writes_nothing() {
    let harness = Harness::new();
    let error = harness
        .manager
        .unlock(&UnlockCredential::password("whatever-password-1"))
        .unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::NotFound);
    assert!(snapshot(harness.data.root()).is_empty());
}

#[test]
fn unlock_wrong_password_fails_without_a_session_or_leakage() {
    let harness = Harness::new();
    let outcome = harness.init();
    let secret = "Wrong-Password-Value-99";
    let error = harness
        .manager
        .unlock(&UnlockCredential::password(secret))
        .unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Auth);
    assert!(!error.message.contains(secret));
    let status = harness.manager.status().unwrap();
    assert!(status.locked);
    assert!(status.session.is_none());

    let unlocked = harness.unlock();
    assert_eq!(unlocked.vault_id, outcome.vault_id);
    assert!(!unlocked.persistent);
    let status = harness.manager.status().unwrap();
    assert!(!status.locked);
    let session = status.session.unwrap();
    assert!(!session.persistent);
    let expires = session.expires_at.unwrap();
    let expected = time_zero() + chrono::Duration::seconds(600);
    assert_eq!(expires, format::rfc3339(expected));
    assert_eq!(
        session.keyring.as_ref().map(|keyring| keyring.state),
        Some(KeyringState::Available)
    );
}

#[test]
fn unlock_recovery_code_ignores_hyphens_spaces_and_case() {
    let harness = Harness::new();
    let outcome = harness.init();
    let noisy = format!(
        "  {}  ",
        outcome.recovery_code.to_uppercase().replace('-', " - ")
    );
    let unlocked = harness
        .manager
        .unlock(&UnlockCredential::recovery_code(noisy))
        .unwrap();
    assert_eq!(unlocked.vault_id, outcome.vault_id);
    // A format-valid but wrong recovery code is an ordinary E_AUTH failure.
    harness.manager.lock().unwrap();
    let error = harness
        .manager
        .unlock(&UnlockCredential::recovery_code("00".repeat(32)))
        .unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Auth);
}

#[test]
fn unlock_with_keyfile_generates_it_once_and_reads_it_back() {
    let harness = Harness::new();
    let keyfile_dir = tempfile::tempdir().unwrap();
    let keyfile_path = keyfile_dir.path().join("grain.key");
    harness
        .manager
        .init(strong_password(), Some(&keyfile_path))
        .unwrap();
    let bytes = std::fs::read(&keyfile_path).unwrap();
    assert_eq!(bytes.len(), 48);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&keyfile_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let unlocked = harness
        .manager
        .unlock(&UnlockCredential::keyfile(&keyfile_path))
        .unwrap();
    assert_eq!(unlocked.vault_id.len(), 32);
    // Unlock must not modify the keyfile.
    assert_eq!(std::fs::read(&keyfile_path).unwrap(), bytes);

    // A different 48 B keyfile is the wrong credential.
    harness.manager.lock().unwrap();
    let wrong = format::Keyfile::generate();
    let wrong_path = keyfile_dir.path().join("wrong.key");
    std::fs::write(&wrong_path, wrong.to_bytes()).unwrap();
    let error = harness
        .manager
        .unlock(&UnlockCredential::keyfile(&wrong_path))
        .unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Auth);

    // Wrong length is E_INVALID (and no session is created).
    let short_path = keyfile_dir.path().join("short.key");
    std::fs::write(&short_path, [0u8; 12]).unwrap();
    let error = harness
        .manager
        .unlock(&UnlockCredential::keyfile(&short_path))
        .unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Invalid);

    // Unreadable/missing keyfile is E_IO.
    let missing = keyfile_dir.path().join("missing.key");
    let error = harness
        .manager
        .unlock(&UnlockCredential::keyfile(&missing))
        .unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Io);
}

#[test]
fn unlock_tries_every_wrap_of_the_same_type() {
    let harness = Harness::new();
    let init = harness.init();
    harness.unlock();
    // Simulate a passwd interrupted after writing the new wrap: both the old
    // and the new password wrap exist and must unlock the same vault.
    let new_password = "Another-Very-Long-Password-7#";
    harness
        .manager
        .write_extra_password_wrap_for_test(new_password)
        .unwrap();
    assert_eq!(wraps_of_type(&harness.manager, WrapType::Password).len(), 2);
    harness.manager.lock().unwrap();
    for password in [strong_password(), new_password] {
        let unlocked = harness
            .manager
            .unlock(&UnlockCredential::password(password))
            .unwrap();
        assert_eq!(unlocked.vault_id, init.vault_id, "{password}");
        harness.manager.lock().unwrap();
    }
}

// ---------------------------------------------------------------------------
// session TTL / persistSession / throttling
// ---------------------------------------------------------------------------

#[test]
fn session_ttl_expires_and_access_never_renews_it() {
    let settings = settings_with(&[("vault.sessionTtlSeconds", json!(60))]);
    let harness = Harness::with_settings(settings);
    harness.init();
    harness.unlock();
    let expires = time_zero() + chrono::Duration::seconds(60);
    harness.clock.advance_seconds(30);
    for _ in 0..3 {
        assert!(!harness.manager.status().unwrap().locked);
        let list = harness.manager.list(None, None).unwrap();
        assert_eq!(list.total, 0);
    }
    // Still the original expiry: status/list never extend the TTL.
    let status = harness.manager.status().unwrap();
    assert_eq!(
        status.session.unwrap().expires_at.unwrap(),
        format::rfc3339(expires)
    );
    harness.clock.advance_seconds(31);
    assert!(harness.manager.status().unwrap().locked);
    let error = harness
        .manager
        .seal_entry(&Credential::HumanSession, "secrets/github.md", &payload())
        .unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Auth);
}

#[test]
fn persistent_session_is_explicit_and_requires_the_keyring() {
    let settings = settings_with(&[("vault.persistSession", json!(true))]);
    let harness = Harness::with_settings(settings);
    harness.init();
    let unlocked = harness.unlock();
    assert!(unlocked.persistent);
    assert!(unlocked.expires_at.is_none());
    let status = harness.manager.status().unwrap();
    let session = status.session.unwrap();
    assert!(session.persistent);
    assert!(session.expires_at.is_none());

    // Without a keyring the same setting must not claim persistence.
    let unavailable = Harness::with_options(
        settings_with(&[("vault.persistSession", json!(true))]),
        FakeBackend::unavailable(),
    );
    unavailable.init();
    let unlocked = unavailable.unlock();
    assert!(!unlocked.persistent);
    assert!(unlocked.expires_at.is_some());
    let status = unavailable.manager.status().unwrap();
    let session = status.session.unwrap();
    assert!(!session.persistent);
    assert_eq!(
        session.keyring.map(|keyring| keyring.state),
        Some(KeyringState::Unavailable)
    );
}

#[test]
fn unlock_throttle_locks_after_five_failures_and_restart_clears_it() {
    let settings = settings_with(&[
        ("vault.unlockMaxAttempts", json!(5)),
        ("vault.unlockLockSeconds", json!(60)),
    ]);
    let harness = Harness::with_settings(settings);
    harness.init();
    let wrong = UnlockCredential::password("Definitely-Wrong-Password-1");
    let first = harness.manager.unlock(&wrong).unwrap_err();
    for _ in 0..4 {
        assert_eq!(
            harness.manager.unlock(&wrong).unwrap_err().code,
            crate::error::ErrorCode::Auth
        );
    }
    // The correct credential is rejected while locked out, with an identical
    // error (no hint about credential correctness).
    let locked = harness.unlock_error();
    assert_eq!(locked.code, crate::error::ErrorCode::Auth);
    assert_eq!(locked.message, first.message);
    // After unlockLockSeconds the counter is reset and the correct password
    // succeeds.
    harness.clock.advance_seconds(60);
    let unlocked = harness.unlock();
    assert_eq!(unlocked.vault_id.len(), 32);

    // A restarted daemon starts with an empty failure counter.
    let restarted = Harness::with_settings(settings_with(&[
        ("vault.unlockMaxAttempts", json!(5)),
        ("vault.unlockLockSeconds", json!(60)),
    ]));
    restarted.init();
    for _ in 0..5 {
        restarted
            .manager
            .unlock(&UnlockCredential::password("wrong password value"))
            .unwrap_err();
    }
    let reopened = restarted.reopen();
    assert!(reopened
        .unlock(&UnlockCredential::password(strong_password()))
        .is_ok());
}

impl Harness {
    fn unlock_error(&self) -> GrainError {
        self.manager
            .unlock(&UnlockCredential::password(strong_password()))
            .unwrap_err()
    }
}

#[test]
fn keyring_probe_is_cached_for_the_process() {
    let harness = Harness::new();
    harness.init_and_unlock();
    assert_eq!(harness.keyring.probe_calls(), 1);
    harness.manager.lock().unwrap();
    harness.unlock();
    assert_eq!(
        harness.keyring.probe_calls(),
        1,
        "the probe result must be cached"
    );
}

// ---------------------------------------------------------------------------
// lock / lockPending
// ---------------------------------------------------------------------------

#[test]
fn lock_writes_pending_then_clears_and_deletes_the_cache() {
    let harness = Harness::new();
    harness.init_and_unlock();
    assert_eq!(harness.keyring.entry_count(), 1);
    harness.manager.lock().unwrap();
    let state = format::read_vault_state(&harness.data).unwrap().unwrap();
    assert!(!state.lock_pending);
    assert_eq!(harness.keyring.entry_count(), 0);
    assert!(harness.manager.status().unwrap().locked);
    // Idempotent.
    harness.manager.lock().unwrap();
    assert!(harness.manager.status().unwrap().locked);
}

#[test]
fn lock_keyring_delete_failure_keeps_lock_pending() {
    let harness = Harness::new();
    harness.init_and_unlock();
    harness.keyring.set_delete_fails(true);
    let error = harness.manager.lock().unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Io);
    let state = format::read_vault_state(&harness.data).unwrap().unwrap();
    assert!(state.lock_pending);
    assert!(harness.manager.status().unwrap().locked);
    // Once deletion works the lock can be completed.
    harness.keyring.set_delete_fails(false);
    harness.manager.lock().unwrap();
    let state = format::read_vault_state(&harness.data).unwrap().unwrap();
    assert!(!state.lock_pending);
    assert_eq!(harness.keyring.entry_count(), 0);
}

#[test]
fn unreadable_state_file_fails_closed_and_blocks_keyring_restore() {
    let settings = settings_with(&[("vault.persistSession", json!(true))]);
    let harness = Harness::with_settings(settings);
    harness.init_and_unlock();
    harness.manager.shutdown();
    // Corrupt the runtime state file: lockPending must be treated as true.
    std::fs::write(format::vault_state_path(&harness.data), b"{broken").unwrap();
    let manager = harness.reopen();
    assert!(manager.status().unwrap().locked);
    assert_eq!(harness.keyring.entry_count(), 1);
    // Lazy restore is refused while lockPending is unknown/true.
    let probes_before = harness.keyring.probe_calls();
    let error = manager
        .seal_entry(&Credential::HumanSession, "secrets/github.md", &payload())
        .unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Auth);
    assert_eq!(
        harness.keyring.probe_calls(),
        probes_before,
        "lockPending must skip the keyring probe/restore path"
    );
    // An explicit unlock clears the pending marker.
    manager
        .unlock(&UnlockCredential::password(strong_password()))
        .unwrap();
    let state = format::read_vault_state(&harness.data).unwrap().unwrap();
    assert!(!state.lock_pending);
}

#[test]
fn shutdown_clears_the_dek_without_deleting_the_keyring_entry() {
    let harness = Harness::new();
    harness.init_and_unlock();
    harness.manager.shutdown();
    assert!(harness.manager.status().unwrap().locked);
    assert_eq!(harness.keyring.entry_count(), 1);
}

// ---------------------------------------------------------------------------
// passwd
// ---------------------------------------------------------------------------

#[test]
fn passwd_keeps_entry_ciphertext_and_other_wraps_byte_identical() {
    let harness = Harness::new();
    let keyfile_dir = tempfile::tempdir().unwrap();
    let keyfile_path = keyfile_dir.path().join("grain.key");
    let init = harness
        .manager
        .init(strong_password(), Some(&keyfile_path))
        .unwrap();
    harness.unlock();
    let block = harness
        .manager
        .seal_entry(&Credential::HumanSession, "secrets/github.md", &payload())
        .unwrap();
    write_entry_file(&harness.data, "secrets/github.md", "GitHub", &block);

    let before = snapshot(harness.data.root());
    let new_password = "Brand-New-Long-Password-3$";
    harness.manager.passwd(new_password).unwrap();
    let after = snapshot(harness.data.root());
    // Entries and non-password wraps are byte-identical.
    assert_eq!(before["secrets/github.md"], after["secrets/github.md"]);
    assert_eq!(
        before["secrets/.vault/meta.json"],
        after["secrets/.vault/meta.json"]
    );
    // The recovery wrap is written once at init; only the password wrap (and
    // nothing else under the data directory) may change.
    let recovery_entries: Vec<&String> = after
        .keys()
        .filter(|path| path.contains("/wraps/"))
        .filter(|path| {
            serde_json::from_slice::<WrapV1>(&after[*path])
                .map(|wrap| wrap.wrap_type == WrapType::Recovery)
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(recovery_entries.len(), 1);
    assert_eq!(
        before.get(recovery_entries[0]),
        after.get(recovery_entries[0])
    );
    let changed: Vec<&String> = after
        .keys()
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert_eq!(
        changed.len(),
        1,
        "only one password wrap may change: {changed:?}"
    );
    // Exactly one password wrap remains; recovery/keyfile/agent wraps did not
    // change.
    assert_eq!(wraps_of_type(&harness.manager, WrapType::Password).len(), 1);
    let recovery_before = wraps_of_type(&harness.manager, WrapType::Recovery);
    assert_eq!(recovery_before.len(), 1);
    assert_eq!(wraps_of_type(&harness.manager, WrapType::Keyfile).len(), 1);

    harness.manager.lock().unwrap();
    assert_eq!(
        harness
            .manager
            .unlock(&UnlockCredential::password(strong_password()))
            .unwrap_err()
            .code,
        crate::error::ErrorCode::Auth
    );
    let unlocked = harness
        .manager
        .unlock(&UnlockCredential::password(new_password))
        .unwrap();
    assert_eq!(unlocked.vault_id, init.vault_id);
    let opened = harness
        .manager
        .open_entry(&Credential::HumanSession, "secrets/github.md")
        .unwrap();
    assert_eq!(opened, payload());
}

#[test]
fn passwd_requires_an_unlocked_session_and_validates_the_password() {
    let harness = Harness::new();
    harness.init();
    let before = snapshot(harness.data.root());
    let error = harness
        .manager
        .passwd("Brand-New-Long-Password-3$")
        .unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Auth);
    assert_eq!(snapshot(harness.data.root()), before);

    harness.unlock();
    let before = snapshot(harness.data.root());
    let error = harness.manager.passwd("short").unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Invalid);
    assert_eq!(snapshot(harness.data.root()), before);
    let error = harness.manager.passwd("Password1234").unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Invalid);
    assert_eq!(snapshot(harness.data.root()), before);
}

#[test]
fn interrupted_passwd_leaves_both_passwords_usable() {
    let harness = Harness::new();
    let init = harness.init();
    harness.unlock();
    let new_password = "Interrupted-Change-Password-5%";
    harness
        .manager
        .write_extra_password_wrap_for_test(new_password)
        .unwrap();
    harness.manager.lock().unwrap();
    for password in [strong_password(), new_password] {
        let unlocked = harness
            .manager
            .unlock(&UnlockCredential::password(password))
            .unwrap();
        assert_eq!(unlocked.vault_id, init.vault_id);
        harness.manager.lock().unwrap();
    }
}

// ---------------------------------------------------------------------------
// keyring lazy restore
// ---------------------------------------------------------------------------

#[test]
fn keyring_restore_is_lazy_and_not_done_at_startup() {
    let settings = settings_with(&[("vault.persistSession", json!(true))]);
    let harness = Harness::with_settings(settings);
    harness.init_and_unlock();
    harness.manager.shutdown();
    let manager = harness.reopen();
    // No eager restore: status stays locked until a secrets access happens.
    assert!(manager.status().unwrap().locked);
    let block = manager
        .seal_entry(&Credential::HumanSession, "secrets/github.md", &payload())
        .unwrap();
    assert!(manager.status().unwrap().session.is_some());
    let opened = manager
        .open_entry_from_block_for_test(&Credential::HumanSession, "secrets/github.md", &block)
        .unwrap();
    assert_eq!(opened, payload());
}

#[test]
fn cached_dek_for_a_replaced_or_expired_session_is_discarded() {
    let harness = Harness::new();
    harness.init_and_unlock();
    harness.manager.shutdown();
    // Tamper with the cached vaultId: it must never be used.
    let username = keyring::cache_username(harness.manager.data_dir_key.as_deref().unwrap());
    let bytes = harness.keyring.entry(&username).expect("cache entry");
    let mut cached = CachedSessionV1::decode(&bytes).unwrap();
    cached.vault_id = "cd".repeat(16);
    harness
        .keyring
        .put_entry(&username, cached.encode().unwrap());
    let manager = harness.reopen();
    assert_eq!(
        manager
            .seal_entry(&Credential::HumanSession, "secrets/github.md", &payload())
            .unwrap_err()
            .code,
        crate::error::ErrorCode::Auth
    );
    // The mismatching cache entry is discarded.
    assert!(harness.keyring.entry(&username).is_none());
    // An explicit unlock still works.
    manager
        .unlock(&UnlockCredential::password(strong_password()))
        .unwrap();
}

// ---------------------------------------------------------------------------
// vault list
// ---------------------------------------------------------------------------

#[test]
fn list_reads_plaintext_metadata_without_unlock_and_keeps_the_tree_unchanged() {
    let harness = Harness::new();
    harness.init();
    let block = {
        // Entries can only be sealed while unlocked; unlock, seal and lock.
        harness.unlock();
        let block = harness
            .manager
            .seal_entry(&Credential::HumanSession, "secrets/github.md", &payload())
            .unwrap();
        harness.manager.lock().unwrap();
        block
    };
    write_entry_file(&harness.data, "secrets/github.md", "GitHub", &block);
    write_entry_file(&harness.data, "secrets/gitlab.md", "GitLab", &block);
    write_entry_file(&harness.data, "secrets/aws.md", "AWS", &block);
    let before = snapshot(harness.data.root());
    let page = harness.manager.list(Some(2), Some(1)).unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.limit, 2);
    assert_eq!(page.offset, 1);
    let paths: Vec<&str> = page
        .entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(paths, vec!["secrets/github.md", "secrets/gitlab.md"]);
    assert_eq!(page.entries[0].title, "GitHub");
    assert_eq!(page.entries[0].created, "2026-12-06");
    // Locked state does not matter and no files changed.
    assert!(harness.manager.status().unwrap().locked);
    assert_eq!(snapshot(harness.data.root()), before);
    // Out-of-range pagination is an empty page, not an error.
    let page = harness.manager.list(None, Some(99)).unwrap();
    assert!(page.entries.is_empty());
    assert_eq!(page.total, 3);
    // Invalid limit is E_INVALID.
    for limit in [0usize, LIST_LIMIT_MAX + 1] {
        assert_eq!(
            harness.manager.list(Some(limit), None).unwrap_err().code,
            crate::error::ErrorCode::Invalid
        );
    }
}

#[test]
fn list_without_a_vault_is_an_empty_success_and_creates_nothing() {
    let harness = Harness::new();
    let page = harness.manager.list(None, None).unwrap();
    assert!(page.entries.is_empty());
    assert_eq!(page.total, 0);
    assert_eq!(page.limit, LIST_LIMIT_DEFAULT);
    assert_eq!(page.offset, 0);
    assert!(snapshot(harness.data.root()).is_empty());
}

// ---------------------------------------------------------------------------
// agents
// ---------------------------------------------------------------------------

#[test]
fn agent_create_list_revoke_and_use_without_a_session() {
    let harness = Harness::new();
    harness.init_and_unlock();
    let created = harness.manager.agent_create("ci").unwrap();
    assert_eq!(created.label, "ci");
    let normalized = crypto::normalize_hex_input(&created.agent_key);
    assert_eq!(normalized.len(), 64);
    // Duplicate label while unlocked is E_CONFLICT.
    assert_eq!(
        harness.manager.agent_create("ci").unwrap_err().code,
        crate::error::ErrorCode::Conflict
    );
    harness.manager.lock().unwrap();

    // list works locked and exposes only label/fingerprint/createdAt.
    let agents = harness.manager.agent_list().unwrap();
    assert_eq!(agents.agents.len(), 1);
    assert_eq!(agents.agents[0].label, "ci");
    assert_eq!(agents.agents[0].fingerprint, created.fingerprint);
    assert!(!created.agent_key.is_empty());

    // Agent credentials work without an unlock session.
    let block = harness
        .manager
        .seal_entry(
            &Credential::agent_key(&created.agent_key),
            "secrets/github.md",
            &payload(),
        )
        .unwrap();
    write_entry_file(&harness.data, "secrets/github.md", "GitHub", &block);
    let opened = harness
        .manager
        .open_entry(
            &Credential::agent_key(&created.agent_key),
            "secrets/github.md",
        )
        .unwrap();
    assert_eq!(opened, payload());
    // ... while the human session path is still locked.
    assert_eq!(
        harness
            .manager
            .open_entry(&Credential::HumanSession, "secrets/github.md")
            .unwrap_err()
            .code,
        crate::error::ErrorCode::Auth
    );
    // create requires an unlocked session.
    assert_eq!(
        harness.manager.agent_create("laptop").unwrap_err().code,
        crate::error::ErrorCode::Auth
    );

    harness
        .manager
        .agent_revoke("ci")
        .expect("revoke needs no session");
    assert_eq!(
        harness
            .manager
            .agent_verify(&created.agent_key)
            .unwrap_err()
            .code,
        crate::error::ErrorCode::Auth
    );
    assert!(harness.manager.agent_list().unwrap().agents.is_empty());
    assert_eq!(
        harness.manager.agent_revoke("ci").unwrap_err().code,
        crate::error::ErrorCode::NotFound
    );
}

#[test]
fn agent_materials_are_outside_the_data_directory() {
    let harness = Harness::new();
    harness.init_and_unlock();
    harness.manager.agent_create("ci").unwrap();
    for bytes in snapshot(harness.data.root()).values() {
        assert!(!String::from_utf8_lossy(bytes).contains("\"fingerprint\""));
    }
    let store = harness.manager.agent_store.as_ref().expect("agent store");
    assert!(!store.dir().starts_with(harness.data.root()));
    assert!(store.dir().is_dir());
}

#[test]
fn agent_unknown_fingerprint_does_not_create_a_bucket() {
    let harness = Harness::new();
    harness.init_and_unlock();
    harness.manager.agent_create("ci").unwrap();
    harness.manager.lock().unwrap();
    for _ in 0..10 {
        assert_eq!(
            harness
                .manager
                .agent_verify(&"00".repeat(32))
                .unwrap_err()
                .code,
            crate::error::ErrorCode::Auth
        );
    }
    assert_eq!(
        harness.manager.state.lock().agent_throttle.bucket_count(),
        0
    );
}

// ---------------------------------------------------------------------------
// entry facade containment
// ---------------------------------------------------------------------------

#[test]
fn entry_operations_reject_paths_outside_secrets() {
    let harness = Harness::new();
    harness.init_and_unlock();
    for path in [
        "notes/github.md",
        "../secrets/github.md",
        "secrets/nested/a.md",
        "secrets/a.txt",
    ] {
        assert_eq!(
            harness
                .manager
                .seal_entry(&Credential::HumanSession, path, &payload())
                .unwrap_err()
                .code,
            crate::error::ErrorCode::Invalid,
            "{path}"
        );
    }
}

#[test]
fn recovering_a_copied_data_directory_works_with_every_credential() {
    // §11.2 acceptance 7 (machine migration part): copy the data directory to a
    // second temporary directory with an independent machine state dir; the
    // password, recovery code and keyfile must all unlock and the same entry
    // payload must decrypt.
    let harness = Harness::new();
    let keyfile_dir = tempfile::tempdir().unwrap();
    let keyfile_path = keyfile_dir.path().join("grain.key");
    let init = harness
        .manager
        .init(strong_password(), Some(&keyfile_path))
        .unwrap();
    harness.unlock();
    let block = harness
        .manager
        .seal_entry(&Credential::HumanSession, "secrets/github.md", &payload())
        .unwrap();
    write_entry_file(&harness.data, "secrets/github.md", "GitHub", &block);

    // Copy the data directory (vault metadata + entry) to a new location.
    let copied_root = tempfile::tempdir().unwrap();
    copy_tree(harness.data.root(), copied_root.path());
    let copied_data = DataDir::resolve_with(Some(copied_root.path()), None, None).unwrap();
    // A plain file copy may not preserve the private modes/DACLs; the documented
    // migration path keeps them (`cp -a`/robocopy ACL) and `doctor --fix-acl`
    // repairs them otherwise. Re-apply them here to model a correct cold copy.
    repair_copied_vault_permissions(&copied_data);
    let other_agent_root = tempfile::tempdir().unwrap();
    let settings = Settings::new();
    let copied = VaultManager::open_with_options(
        &copied_data,
        &settings,
        VaultOptions {
            clock: Some(harness.clock.clone()),
            keyring: Some(Arc::new(FakeBackend::unavailable())),
            agent_base_dir: Some(other_agent_root.path().to_path_buf()),
        },
    )
    .unwrap();
    for credential in [
        UnlockCredential::password(strong_password()),
        UnlockCredential::recovery_code(init.recovery_code.clone()),
        UnlockCredential::keyfile(&keyfile_path),
    ] {
        let unlocked = copied.unlock(&credential).expect("credential unlocks");
        assert_eq!(unlocked.vault_id, init.vault_id);
        let opened = copied
            .open_entry(&Credential::HumanSession, "secrets/github.md")
            .unwrap();
        assert_eq!(opened, payload());
        copied.lock().unwrap();
    }
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Re-apply the private permissions a correct cold migration preserves/repairs.
fn repair_copied_vault_permissions(data: &DataDir) {
    let mut stack = vec![data.secrets_dir()];
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            crate::platform::reset_private_dacl(&path, true).unwrap();
            for entry in std::fs::read_dir(&path).unwrap().flatten() {
                stack.push(entry.path());
            }
        } else if path.is_file() {
            crate::platform::reset_private_dacl(&path, false).unwrap();
        }
    }
    crate::platform::reset_private_dacl(&data.grain_dir(), true).unwrap();
    let state = crate::vault::format::vault_state_path(data);
    if state.is_file() {
        crate::platform::reset_private_dacl(&state, false).unwrap();
    }
}

// ---------------------------------------------------------------------------
// small helpers added to the manager for tests
// ---------------------------------------------------------------------------

impl VaultManager {
    /// Decrypt an already-sealed block through the manager facade (no entry file
    /// involved); used by tests that only exercise credential resolution.
    fn open_entry_from_block_for_test(
        &self,
        credential: &Credential,
        rel_path: &str,
        block: &SecretBlock,
    ) -> Result<SecretPayload> {
        let (dek, normalized, vault_id) = self.resolve_entry_context(credential, rel_path)?;
        crypto::open_entry(&dek, &vault_id, &normalized, block)
    }
}
#[cfg(unix)]
#[test]
fn vault_permissions_fail_closed_on_wide_paths() {
    use std::os::unix::fs::PermissionsExt;
    let harness = Harness::new();
    harness.init();
    let vault_dir = format::vault_dir(&harness.data);
    std::fs::set_permissions(&vault_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let error = harness.manager.status().unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Io);
    assert_eq!(error.reason(), Some("permissions_not_private"));
    let error = harness
        .manager
        .unlock(&UnlockCredential::password(strong_password()))
        .unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Io);

    // Explicit repair is the documented path (doctor --fix-acl uses the same
    // primitive); after it the vault works again.
    crate::platform::reset_private_dacl(&vault_dir, true).unwrap();
    assert!(harness.manager.status().is_ok());
}
/// §5.11/§6.6: a Linux parent-directory fsync failure after a vault control
/// file rename must fail the operation (`E_IO`/`dir_fsync_failed`) and must not
/// report a created vault; a retry is possible because `meta.json` was never
/// written.
#[cfg(target_os = "linux")]
#[test]
fn init_dir_fsync_failure_is_io_and_leaves_no_vault() {
    let harness = Harness::new();
    crate::platform::fail_next_dir_fsync();
    let error = harness.manager.init(strong_password(), None).unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Io);
    assert_eq!(error.reason(), Some("dir_fsync_failed"));
    assert!(!format::meta_path(&harness.data).exists());
    // Retry (residual wraps are cleared by init) succeeds.
    harness.init();
    assert!(harness.manager.status().unwrap().exists);
}
