//! Password-vault integration tests for the daemon and writer
//! (`tasks 4.1-4.3`, `docs/architecture.md` §4.3, §6.6, §7.4, §7.7, §10.4).
//!
//! Every test uses a temporary data directory, an in-process real daemon
//! (unless it targets the writer directly) and debug-only test hooks:
//!
//! * `GRAIN_TEST_VAULT_KEYRING=memory` — process-local keyring backend, so no
//!   real Credential Manager/Secret Service entry is created;
//! * `GRAIN_TEST_VAULT_AGENT_DIR` — machine-level agent material stays inside a
//!   process-lifetime temporary directory.
//!
//! Tests that observe the shared in-memory keyring run serialized.

#![cfg(test)]

use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use grain_core::config::Settings;
use grain_core::ipc_client::{self, IpcClient};
use grain_core::layout::DataDir;
use grain_core::vault;
use serde_json::{json, Value};
use tempfile::TempDir;

use crate::writer::{WriteOp, WriterHandle};

const PASSWORD: &str = "Correct-Horse-Battery-Staple-9!";

fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Install the vault test hooks once per process (debug builds only).
fn install_env() {
    static DONE: Mutex<bool> = Mutex::new(false);
    static AGENT_DIR: OnceLock<TempDir> = OnceLock::new();
    let mut done = DONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if *done {
        return;
    }
    let agent_dir = AGENT_DIR.get_or_init(|| TempDir::new().expect("agent test dir"));
    std::env::set_var(vault::agent::AGENT_DIR_ENV, agent_dir.path());
    std::env::set_var(vault::keyring::KEYRING_TEST_ENV, "memory");
    std::env::set_var(vault::kdf::KDF_TEST_ENV, "low");
    *done = true;
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("ephemeral port");
    listener.local_addr().unwrap().port()
}

/// Prepare an existing or fresh data directory plus settings (TCP IPC so the
/// tests do not depend on AF_UNIX).
fn prepare_data(root: &std::path::Path, pairs: &[(&str, Value)]) -> (DataDir, u16) {
    install_env();
    let data = DataDir::resolve_with(Some(root), None, None).expect("resolve data dir");
    data.ensure_runtime().expect("runtime dirs");
    let mut settings = Settings::new();
    settings.set("daemon.port", json!(free_port())).unwrap();
    settings
        .set("daemon.startTimeoutSeconds", json!(30))
        .unwrap();
    settings.set("ipc.mode", json!("http")).unwrap();
    for (key, value) in pairs {
        settings.set(key, value.clone()).unwrap();
    }
    settings.save(&data.settings_path()).unwrap();
    (data, settings.daemon_port())
}

struct VaultDaemon {
    _dir: TempDir,
    data: DataDir,
    #[allow(dead_code)]
    port: u16,
    join: Option<JoinHandle<i32>>,
}

impl VaultDaemon {
    fn start(pairs: &[(&str, Value)]) -> Self {
        let dir = TempDir::new().expect("temp dir");
        Self::start_in(dir, pairs)
    }

    fn start_in(dir: TempDir, pairs: &[(&str, Value)]) -> Self {
        let (data, port) = prepare_data(dir.path(), pairs);
        let mut daemon = Self {
            _dir: dir,
            data,
            port,
            join: None,
        };
        daemon.spawn();
        daemon
    }

    fn spawn(&mut self) {
        install_env();
        let path = self.data.root().to_path_buf();
        let join = std::thread::Builder::new()
            .name("grain-vault-test-daemon".to_string())
            .spawn(move || crate::daemon::run_foreground(Some(path)))
            .expect("spawn daemon thread");
        self.join = Some(join);
        self.wait_ready();
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(Some(record)) = ipc_client::read_daemon_record(&self.data) {
                if record.port != 0 {
                    self.port = record.port;
                    if let Ok(Some(health)) = ipc_client::http_health(&self.data) {
                        if health.ready {
                            return;
                        }
                    }
                }
            }
            if self
                .join
                .as_ref()
                .is_some_and(std::thread::JoinHandle::is_finished)
            {
                panic!("daemon 线程提前退出");
            }
            assert!(
                Instant::now() < deadline,
                "daemon 未在 30 秒内就绪（data dir {}）",
                self.data.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Graceful stop; the daemon must exit 0.
    fn stop(&mut self) {
        let Some(join) = self.join.take() else {
            return;
        };
        let _ = ipc_client::stop_daemon(&self.data);
        let deadline = Instant::now() + Duration::from_secs(15);
        while !join.is_finished() {
            assert!(Instant::now() < deadline, "daemon 未在 15 秒内退出");
            std::thread::sleep(Duration::from_millis(10));
        }
        let code = join.join().expect("daemon thread");
        assert_eq!(code, 0, "daemon 应正常退出");
    }

    /// Restart the daemon on the same data directory with a fresh free port.
    fn restart(&mut self) {
        self.stop();
        let mut settings = Settings::load(&self.data.settings_path()).unwrap();
        let port = free_port();
        settings.set("daemon.port", json!(port)).unwrap();
        settings.save(&self.data.settings_path()).unwrap();
        self.spawn();
    }

    fn ipc(&self) -> IpcClient {
        IpcClient::connect(&self.data).expect("connect IPC")
    }
}

impl Drop for VaultDaemon {
    fn drop(&mut self) {
        self.stop();
    }
}

fn call(c: &mut IpcClient, method: &str, params: Option<Value>) -> Value {
    c.call_raw(method, params)
        .unwrap_or_else(|error| panic!("{method} 失败: {error}"))
}

fn call_err(c: &mut IpcClient, method: &str, params: Option<Value>) -> grain_core::GrainError {
    match c.call_raw(method, params) {
        Ok(value) => panic!("{method} 应返回错误，实际成功：{value}"),
        Err(error) => error,
    }
}
fn data_dir_key(data: &DataDir) -> String {
    vault::agent::data_dir_key(data).expect("data dir key")
}

fn vault_cache_entry(data: &DataDir) -> Option<Vec<u8>> {
    vault::keyring::test_memory_entry(&vault::keyring::cache_username(&data_dir_key(data)))
}

// ---------------------------------------------------------------------------
// Task 4.1: daemon startup / readiness / shutdown
// ---------------------------------------------------------------------------

#[test]
fn vault_startup_without_vault_is_ready_readonly_and_creates_no_skeleton() {
    let _guard = serial_guard();
    install_env();
    let daemon = VaultDaemon::start(&[]);
    let health = ipc_client::http_health(&daemon.data)
        .expect("health")
        .expect("daemon running");
    assert!(health.ready, "daemon ready without a vault");
    assert!(health.index_ready);

    let mut client = daemon.ipc();
    let status = call(&mut client, "vault.status", None);
    assert_eq!(
        status,
        json!({"vault": {"exists": false, "locked": true, "vaultId": null, "session": null}})
    );
    assert!(
        !daemon.data.secrets_dir().exists(),
        "status must not create secrets/"
    );
    let notes = call(&mut client, "notes.list", Some(json!({"limit": 10})));
    assert_eq!(notes["total"], 0);
}

#[test]
fn vault_startup_with_locked_vault_reports_locked_and_does_not_probe_keyring() {
    let _guard = serial_guard();
    install_env();
    let dir = TempDir::new().unwrap();
    let (data, _) = prepare_data(dir.path(), &[]);
    let settings = Settings::load(&data.settings_path()).unwrap();
    let manager = vault::VaultManager::open_readonly(&data, &settings).unwrap();
    manager.init(PASSWORD, None).unwrap();
    drop(manager);

    let probes_before = vault::keyring::test_memory_probe_calls();
    let daemon = VaultDaemon::start_in(dir, &[]);
    assert_eq!(
        vault::keyring::test_memory_probe_calls(),
        probes_before,
        "startup must not probe the keyring"
    );
    let mut client = daemon.ipc();
    let status = call(&mut client, "vault.status", None);
    assert_eq!(status["vault"]["exists"], true);
    assert_eq!(status["vault"]["locked"], true);
    assert!(status["vault"]["session"].is_null());
    assert!(status["vault"]["vaultId"].is_string());
    // notes read path stays available with a locked vault.
    let notes = call(&mut client, "notes.list", Some(json!({"limit": 10})));
    assert_eq!(notes["total"], 0);
}

#[test]
fn vault_startup_with_corrupt_metadata_is_ready_and_status_is_io() {
    let _guard = serial_guard();
    install_env();
    let dir = TempDir::new().unwrap();
    let (data, _) = prepare_data(dir.path(), &[]);
    let settings = Settings::load(&data.settings_path()).unwrap();
    let manager = vault::VaultManager::open_readonly(&data, &settings).unwrap();
    manager.init(PASSWORD, None).unwrap();
    drop(manager);
    let meta = vault::format::meta_path(&data);
    std::fs::write(&meta, b"{truncated").unwrap();
    let corrupt = std::fs::read(&meta).unwrap();

    let daemon = VaultDaemon::start_in(dir, &[]);
    let health = ipc_client::http_health(&daemon.data)
        .expect("health")
        .expect("daemon running");
    assert!(health.ready, "corrupt vault metadata must not block ready");
    let mut client = daemon.ipc();
    let error = call_err(&mut client, "vault.status", None);
    assert_eq!(error.code, grain_core::ErrorCode::Io);
    let notes = call(&mut client, "notes.list", Some(json!({"limit": 10})));
    assert_eq!(notes["total"], 0);
    assert_eq!(std::fs::read(&meta).unwrap(), corrupt, "meta overwritten");
}

#[test]
fn vault_startup_with_lock_pending_skips_keyring_restore() {
    let _guard = serial_guard();
    install_env();
    let dir = TempDir::new().unwrap();
    let (data, _) = prepare_data(dir.path(), &[]);
    let settings = Settings::load(&data.settings_path()).unwrap();
    let manager = vault::VaultManager::open_readonly(&data, &settings).unwrap();
    manager.init(PASSWORD, None).unwrap();
    manager
        .unlock(&vault::UnlockCredential::password(PASSWORD))
        .unwrap();
    manager.shutdown();
    drop(manager);
    assert!(vault_cache_entry(&data).is_some(), "session cache written");
    // Simulate a previous lock that failed to delete the keyring entry.
    vault::format::write_vault_state(
        &data,
        &vault::format::VaultStateV1::new(true, grain_core::layout::now_rfc3339()),
    )
    .unwrap();

    let probes_before = vault::keyring::test_memory_probe_calls();
    let daemon = VaultDaemon::start_in(dir, &[]);
    assert_eq!(
        vault::keyring::test_memory_probe_calls(),
        probes_before,
        "lockPending=true must skip keyring restore/probe at startup"
    );
    let mut client = daemon.ipc();
    let status = call(&mut client, "vault.status", None);
    assert_eq!(status["vault"]["locked"], true);
    // Explicit unlock clears the pending marker.
    let unlocked = call(
        &mut client,
        "vault.unlock",
        Some(json!({"password": PASSWORD})),
    );
    assert!(unlocked["vaultId"].is_string());
    let state = vault::format::read_vault_state(&daemon.data)
        .unwrap()
        .unwrap();
    assert!(!state.lock_pending);
}

#[test]
fn vault_shutdown_keeps_the_keyring_cache_entry() {
    let _guard = serial_guard();
    install_env();
    let mut daemon = VaultDaemon::start(&[]);
    let mut client = daemon.ipc();
    call(
        &mut client,
        "vault.create",
        Some(json!({"password": PASSWORD})),
    );
    call(
        &mut client,
        "vault.unlock",
        Some(json!({"password": PASSWORD})),
    );
    let key = vault::keyring::cache_username(&data_dir_key(&daemon.data));
    assert!(vault::keyring::test_memory_entry(&key).is_some());

    daemon.stop();
    assert!(
        vault::keyring::test_memory_entry(&key).is_some(),
        "shutdown must not delete the keyring cache"
    );
    daemon.restart();
    let status = call(&mut daemon.ipc(), "vault.status", None);
    assert_eq!(status["vault"]["locked"], true, "no eager restore");
    assert!(vault::keyring::test_memory_entry(&key).is_some());
}

// ---------------------------------------------------------------------------
// Task 4.2: IPC method shapes / error codes
// ---------------------------------------------------------------------------

#[test]
fn ipc_vault_lifecycle_shapes_and_error_codes() {
    let _guard = serial_guard();
    install_env();
    let daemon = VaultDaemon::start(&[]);
    let mut client = daemon.ipc();

    // read-only before creation.
    assert_eq!(
        call(&mut client, "vault.list", None),
        json!({"entries": [], "total": 0, "limit": 100, "offset": 0})
    );

    // weak password is a validation error, no vault files.
    let error = call_err(
        &mut client,
        "vault.create",
        Some(json!({"password": "Password1234"})),
    );
    assert_eq!(error.code, grain_core::ErrorCode::Invalid);

    let created = call(
        &mut client,
        "vault.create",
        Some(json!({"password": PASSWORD})),
    );
    let vault_id = created["vaultId"].as_str().expect("vaultId").to_string();
    assert_eq!(vault_id.len(), 32);
    let recovery = created["recoveryCode"].as_str().expect("recoveryCode");
    assert_eq!(recovery.chars().count(), 64 + 7);
    assert_eq!(recovery.matches('-').count(), 7);
    assert_eq!(
        call_err(
            &mut client,
            "vault.create",
            Some(json!({"password": PASSWORD}))
        )
        .code,
        grain_core::ErrorCode::Conflict
    );

    // unlock requires exactly one credential.
    for params in [
        json!({}),
        json!({"password": PASSWORD, "recoveryCode": recovery}),
    ] {
        let error = call_err(&mut client, "vault.unlock", Some(params));
        assert_eq!(error.code, grain_core::ErrorCode::Invalid);
        assert_eq!(error.reason(), Some("credential_required"));
    }
    let error = call_err(
        &mut client,
        "vault.unlock",
        Some(json!({"password": "Definitely-Wrong-Password-1"})),
    );
    assert_eq!(error.code, grain_core::ErrorCode::Auth);

    // recovery-code input accepts uppercase/spaces/hyphens.
    let noisy = format!(" {} ", recovery.to_uppercase().replace('-', " - "));
    let unlocked = call(
        &mut client,
        "vault.unlock",
        Some(json!({"recoveryCode": noisy})),
    );
    assert_eq!(unlocked["vaultId"], vault_id);
    assert_eq!(unlocked["persistent"], false);
    assert!(unlocked["expiresAt"].is_string());

    let status = call(&mut client, "vault.status", None);
    assert_eq!(status["vault"]["exists"], true);
    assert_eq!(status["vault"]["locked"], false);
    assert_eq!(status["vault"]["vaultId"], vault_id);
    let session = &status["vault"]["session"];
    assert_eq!(session["persistent"], false);
    assert!(session["expiresAt"].is_string());
    assert_eq!(session["keyring"]["state"], "available");

    // list is flat and reads plaintext metadata without unlocking. p1-secrets-agent:
    // metadata now comes from the authoritative objects (§5.5), so the entry is
    // created through the same single-writer IPC path the CLI uses.
    let created_entry = call(
        &mut client,
        "vault.set",
        Some(json!({"title": "GitHub", "fields": [{"key": "username", "value": "alice"}]})),
    );
    assert_eq!(created_entry["action"], "created");
    let list = call(
        &mut client,
        "vault.list",
        Some(json!({"limit": 10, "offset": 0})),
    );
    assert_eq!(list["total"], 1);
    assert_eq!(list["limit"], 10);
    assert_eq!(list["entries"][0]["path"], "secrets/GitHub.md");
    assert_eq!(list["entries"][0]["title"], "GitHub");
    assert!(list["entries"][0]["created"].is_string());
    assert!(list["entries"][0]["updated"].is_string());
    assert!(list["entries"][0].get("fields").is_none());

    // passwd: weak rejected, strong succeeds; old password stops working.
    let new_password = "Brand-New-Long-Password-3$";
    assert_eq!(
        call_err(
            &mut client,
            "vault.passwd",
            Some(json!({"newPassword": "short"}))
        )
        .code,
        grain_core::ErrorCode::Invalid
    );
    assert_eq!(
        call(
            &mut client,
            "vault.passwd",
            Some(json!({"newPassword": new_password}))
        ),
        json!({"ok": true})
    );
    assert_eq!(
        call(&mut client, "vault.lock", None),
        json!({"locked": true})
    );
    // idempotent lock
    assert_eq!(
        call(&mut client, "vault.lock", None),
        json!({"locked": true})
    );
    assert_eq!(
        call_err(
            &mut client,
            "vault.unlock",
            Some(json!({"password": PASSWORD}))
        )
        .code,
        grain_core::ErrorCode::Auth
    );
    assert_eq!(
        call(
            &mut client,
            "vault.unlock",
            Some(json!({"password": new_password}))
        )["vaultId"],
        vault_id
    );
    let error = call_err(
        &mut client,
        "vault.passwd",
        Some(json!({"newPassword": "short"})),
    );
    assert_eq!(error.code, grain_core::ErrorCode::Invalid);

    // agents: create/list/revoke shapes and errors.
    let agent = call(
        &mut client,
        "vault.agent.create",
        Some(json!({"label": "ci"})),
    );
    assert_eq!(agent["label"], "ci");
    assert_eq!(agent["fingerprint"].as_str().unwrap().len(), 64);
    let agent_key = agent["agentKey"].as_str().expect("agentKey").to_string();
    assert_eq!(vault::crypto::normalize_hex_input(&agent_key).len(), 64);
    assert!(agent["createdAt"].is_string());
    assert_eq!(
        call_err(
            &mut client,
            "vault.agent.create",
            Some(json!({"label": "ci"}))
        )
        .code,
        grain_core::ErrorCode::Conflict
    );
    let agents = call(&mut client, "vault.agent.list", None);
    assert_eq!(agents["agents"][0]["label"], "ci");
    assert_eq!(agents["agents"][0]["fingerprint"], agent["fingerprint"]);
    assert!(agents["agents"][0].get("agentKey").is_none());
    assert_eq!(
        call(
            &mut client,
            "vault.agent.revoke",
            Some(json!({"label": "ci"}))
        ),
        json!({"label": "ci", "revoked": true})
    );
    assert_eq!(
        call(&mut client, "vault.agent.list", None),
        json!({"agents": []})
    );
    assert_eq!(
        call_err(
            &mut client,
            "vault.agent.revoke",
            Some(json!({"label": "ci"}))
        )
        .code,
        grain_core::ErrorCode::NotFound
    );

    // vault.get is implemented by p1-secrets-agent: an unknown title is
    // E_NOT_FOUND (still unlocked here), never a deferred P0 method.
    assert_eq!(
        call_err(&mut client, "vault.get", Some(json!({"title": "Missing"}))).code,
        grain_core::ErrorCode::NotFound
    );
    // Agent create requires an unlocked session.
    call(&mut client, "vault.lock", None);
    assert_eq!(
        call_err(
            &mut client,
            "vault.agent.create",
            Some(json!({"label": "locked"}))
        )
        .code,
        grain_core::ErrorCode::Auth
    );
}

#[test]
fn ipc_vault_list_is_readonly_paginated_and_unlock_free() {
    let _guard = serial_guard();
    install_env();
    let dir = TempDir::new().unwrap();
    let (data, _) = prepare_data(dir.path(), &[]);
    let settings = Settings::load(&data.settings_path()).unwrap();
    let manager = vault::VaultManager::open_readonly(&data, &settings).unwrap();
    manager.init(PASSWORD, None).unwrap();
    drop(manager);
    // p1-secrets-agent: entries are created through the same engine/writer path
    // the daemon uses, and listing reads the authoritative objects (§5.5).
    {
        let engine = grain_core::engine::Engine::open(data.clone()).unwrap();
        engine
            .vault()
            .unlock(&vault::UnlockCredential::password(PASSWORD))
            .unwrap();
        for name in ["aws", "github", "gitlab"] {
            engine
                .secret_set(
                    &vault::Credential::HumanSession,
                    name,
                    vec![grain_core::vault::crypto::SecretField::new("token", "x")],
                )
                .unwrap();
        }
    }
    let files_before = std::fs::read_dir(data.secrets_dir()).unwrap().count();

    let daemon = VaultDaemon::start_in(dir, &[]);
    let mut client = daemon.ipc();
    let page = call(
        &mut client,
        "vault.list",
        Some(json!({"limit": 2, "offset": 1})),
    );
    assert_eq!(page["total"], 3);
    assert_eq!(page["limit"], 2);
    assert_eq!(page["offset"], 1);
    let paths: Vec<&str> = page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["secrets/github.md", "secrets/gitlab.md"]);
    let empty = call(&mut client, "vault.list", Some(json!({"offset": 99})));
    assert_eq!(empty["entries"], json!([]));
    assert_eq!(empty["total"], 3);
    assert_eq!(
        daemon.data.secrets_dir().read_dir().unwrap().count(),
        files_before
    );
    let github_file = std::fs::read_to_string(daemon.data.secrets_dir().join("github.md")).unwrap();
    assert!(github_file.contains("title: github"), "{github_file}");
    assert!(
        !github_file.contains("token") && !github_file.contains("value"),
        "list must not expose encrypted fields: {github_file}"
    );
}

// ---------------------------------------------------------------------------
// Task 4.3: vault writes take the daemon write lock; reads do not
// ---------------------------------------------------------------------------

#[test]
fn vault_write_lock_rejects_mutations_during_maintenance_but_keeps_reads_and_state_clean() {
    let _guard = serial_guard();
    install_env();
    let dir = TempDir::new().unwrap();
    let (data, _) = prepare_data(dir.path(), &[]);
    let engine = Arc::new(grain_core::engine::Engine::open(data.clone()).unwrap());
    let writer = WriterHandle::spawn(engine.clone(), None, None).unwrap();
    let client = writer.client();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // The daemon-level write lock is held (startup recovery / long maintenance).
    client.begin_maintenance();
    let error = runtime
        .block_on(client.submit(WriteOp::VaultInit {
            password: PASSWORD.to_string(),
            keyfile: None,
        }))
        .unwrap_err();
    assert_eq!(error.code, grain_core::ErrorCode::Busy);
    assert_eq!(error.reason(), Some("maintenance"));
    // No partial vault state was published.
    assert!(!vault::format::meta_path(&data).exists());
    assert!(!data.secrets_dir().exists());

    // Read commands do not take the write lock and complete while it is held.
    let started = Instant::now();
    let status = engine.vault().status().unwrap();
    assert!(!status.exists);
    assert!(engine.vault().list(None, None).unwrap().entries.is_empty());
    assert!(engine.vault().agent_list().unwrap().agents.is_empty());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "vault reads must not wait for the write lock"
    );

    client.end_maintenance();
    let created = runtime
        .block_on(client.submit(WriteOp::VaultInit {
            password: PASSWORD.to_string(),
            keyfile: None,
        }))
        .expect("vault init succeeds after the lock is released");
    assert_eq!(created["vaultId"].as_str().unwrap().len(), 32);
    assert!(vault::format::meta_path(&data).exists());
    assert!(writer.shutdown(Duration::from_secs(10)));
}
