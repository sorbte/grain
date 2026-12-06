//! Consumer-side contracts for the P1 secrets surface (design D1, task 1.2).
//!
//! `p1-vault-core` owns the real cryptography, key hierarchy, human sessions,
//! agent-material verification and per-label failure throttling; this change
//! must not re-implement any of it. This module fixes the *consumer* shape the
//! secrets engine is allowed to depend on and adapts the landed facade:
//!
//! * [`SecretsCrypto`] — `vault_id()` / `seal(credential, rel_path, payload)` /
//!   `open(credential, rel_path, block)`. `seal` matches the landed
//!   [`crate::vault::VaultManager::seal_entry`] exactly (fresh nonce, AAD bound
//!   to the normalized relative path). `open` takes the already-read
//!   [`SecretBlock`] and uses
//!   [`crate::vault::VaultManager::open_entry_block`] so the authoritative
//!   object remains the read source and `secrets/*.md` is never read directly
//!   (§5.5).
//! * [`Credential`] — re-export of the landed vault credential type.
//! * [`VaultAccessError`] — stable classification of vault failures plus the
//!   lossy mapping used by the CLI/MCP surface (`E_AUTH` for missing/locked/
//!   invalid credential, `E_IO`/`secret_integrity` for AAD/GCM failures,
//!   `E_UNSUPPORTED` for future versions). Missing-vault and locked errors are
//!   normalized to `E_AUTH` with an actionable message and no
//!   `context.reason` (§7.5, design D11).
//! * [`audit_plaintext_read`] — the fail-closed audit append that must succeed
//!   before any plaintext is returned (§5.7/§6.6); this only calls the landed
//!   [`crate::audit::AuditSink`], it does not implement audit core.
//!
//! Test doubles live in the `#[cfg(test)]` [`testing`] module: fakes are never
//! compiled into a release binary and there is no runtime "no encryption / no
//! audit" switch (design D1).

use crate::audit::{AuditChannel, AuditOp, AuditResult, AuditSink};
use crate::error::{ErrorCode, GrainError, Result};
use crate::vault::crypto::{SecretBlock, SecretPayload};
use crate::vault::VaultManager;

pub use crate::vault::Credential;

// ---------------------------------------------------------------------------
// Encryption boundary
// ---------------------------------------------------------------------------

/// Entry encryption/decryption as consumed by the secrets engine (design D1).
///
/// Implementations are provided by `p1-vault-core` (production) and by the
/// test-only fake; the secrets engine never holds a DEK or a key itself.
pub trait SecretsCrypto: Send + Sync {
    /// Current `vaultId` from `secrets/.vault/meta.json`.
    ///
    /// A missing vault is reported as `E_AUTH` after [`map_vault_error`], per
    /// the `secret_*` credential-gating contract.
    fn vault_id(&self) -> Result<String>;

    /// Encrypt a validated payload under `rel_path`, using a fresh random
    /// nonce and AAD `main:v1:<vaultId>:<normalized path>`.
    fn seal(
        &self,
        credential: &Credential,
        rel_path: &str,
        payload: &SecretPayload,
    ) -> Result<SecretBlock>;

    /// Decrypt and validate an already-read block under the AAD of `rel_path`.
    ///
    /// A path/vault mismatch, tampering or payload damage returns
    /// `E_IO`/`secret_integrity` (or `E_UNSUPPORTED` for a future version) and
    /// never partial plaintext.
    fn open(
        &self,
        credential: &Credential,
        rel_path: &str,
        block: &SecretBlock,
    ) -> Result<SecretPayload>;
}

/// The `vaultId` of the landed vault facade, in the [`SecretsCrypto`] shape.
///
/// Missing/unreadable metadata follows the same `E_AUTH` normalization as
/// [`map_vault_error`].
pub fn vault_id_of(manager: &VaultManager) -> Result<String> {
    let status = manager.status()?;
    status
        .vault_id
        .ok_or_else(|| VaultAccessError::MissingVault.to_error())
}

/// Production adapter: the secrets engine consumes the landed vault facade
/// without re-implementing any cryptography or credential throttling.
impl SecretsCrypto for VaultManager {
    fn vault_id(&self) -> Result<String> {
        vault_id_of(self)
    }

    fn seal(
        &self,
        credential: &Credential,
        rel_path: &str,
        payload: &SecretPayload,
    ) -> Result<SecretBlock> {
        self.seal_entry(credential, rel_path, payload)
            .map_err(map_vault_error)
    }

    fn open(
        &self,
        credential: &Credential,
        rel_path: &str,
        block: &SecretBlock,
    ) -> Result<SecretPayload> {
        self.open_entry_block(credential, rel_path, block)
            .map_err(map_vault_error)
    }
}

// ---------------------------------------------------------------------------
// Error mapping (design D11, §7.5)
// ---------------------------------------------------------------------------

/// Stable consumer classification of a vault failure (design D1).
///
/// The landed vault facade folds per-label rate limiting into `E_AUTH` with
/// `context.reason = agent_credential` (a locked label and an invalid code are
/// intentionally indistinguishable, §6.6), so [`from_error`](Self::from_error)
/// never produces [`RateLimited`](Self::RateLimited); the variant exists for
/// the documented contract and the test fake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultAccessError {
    /// `secrets/.vault/meta.json` does not exist.
    MissingVault,
    /// No human session / expired session / `lockPending`.
    Locked,
    /// Agent credential invalid, revoked, material missing/corrupt or throttled.
    AuthDenied,
    /// A known agent label is locked out for `retry_after_secs`.
    RateLimited { retry_after_secs: u64 },
    /// GCM/AAD verification failure (`secret_integrity`).
    Integrity,
    /// Block/payload version above v1.
    Unsupported,
    /// Vault material/storage IO (message never contains key or plaintext).
    Io(String),
}

impl VaultAccessError {
    /// Classify an error produced by `p1-vault-core`.
    ///
    /// The vault uses `E_NOT_FOUND`/`vault_missing` for an absent vault and
    /// `E_AUTH` with an internal reason for locked/invalid credentials; the
    /// secrets surface must present all of them as `E_AUTH` (§7.5, D11).
    pub fn from_error(error: &GrainError) -> Self {
        match error.code {
            ErrorCode::Unsupported => Self::Unsupported,
            ErrorCode::NotFound if error.reason() == Some("vault_missing") => Self::MissingVault,
            ErrorCode::Auth => match error.reason() {
                Some("vault_locked") => Self::Locked,
                _ => Self::AuthDenied,
            },
            ErrorCode::Io if error.reason() == Some("secret_integrity") => Self::Integrity,
            ErrorCode::Io => Self::Io(error.message.clone()),
            // Path/format validation is a caller bug handled before the vault
            // boundary; classify conservatively as IO without inventing a code.
            _ => Self::Io(error.message.clone()),
        }
    }

    /// Map back to the stable `E_*` error surface (§7.5, D11).
    ///
    /// Credential failures become `E_AUTH` with a distinguishing message and
    /// **no** `context.reason` (D11); integrity failures keep the documented
    /// `E_IO`/`secret_integrity`; an unsupported version stays
    /// `E_UNSUPPORTED`.
    pub fn to_error(&self) -> GrainError {
        match self {
            Self::MissingVault => GrainError::auth("密码库未初始化，请先运行 grain vault init"),
            Self::Locked => GrainError::auth("密码库已锁定，请先运行 grain vault unlock"),
            Self::AuthDenied => GrainError::auth("凭据无效、已撤销或已锁定"),
            Self::RateLimited { retry_after_secs } => {
                GrainError::auth(format!("凭据失败次数过多，请 {retry_after_secs} 秒后再试"))
            }
            Self::Integrity => {
                crate::secrets::secret_integrity("密码条目密文校验失败（vaultId 或路径不匹配）")
            }
            Self::Unsupported => GrainError::unsupported("密码条目格式版本过高，请升级 Grain"),
            Self::Io(message) => GrainError::io(message.clone()),
        }
    }
}

/// Normalize a vault error into the `secret_*` surface contract.
///
/// Credential failures become `E_AUTH` (missing vault included), integrity
/// errors keep `E_IO`/`secret_integrity`, and caller-side `E_INVALID` path
/// errors are passed through untouched (validation precedes credential
/// handling, design D11).
pub fn map_vault_error(error: GrainError) -> GrainError {
    match error.code {
        ErrorCode::Auth => VaultAccessError::from_error(&error).to_error(),
        ErrorCode::NotFound if error.reason() == Some("vault_missing") => {
            VaultAccessError::MissingVault.to_error()
        }
        _ => error,
    }
}

// ---------------------------------------------------------------------------
// Audit fail-closed consumption (§5.7/§6.6)
// ---------------------------------------------------------------------------

/// Append the mandatory plaintext-read audit record and propagate failures.
///
/// Callers MUST invoke this *before* building/returning any plaintext response;
/// `p1-audit-core` guarantees `Ok` only after a durable append. A failure is
/// returned unchanged (`E_IO`) so the caller can fail closed with no plaintext.
pub fn audit_plaintext_read(
    sink: &dyn AuditSink,
    channel: AuditChannel,
    entry: &str,
    op: AuditOp,
) -> Result<()> {
    sink.append_read(channel, entry, op, AuditResult::Ok)
}

// ---------------------------------------------------------------------------
// Test doubles (never compiled into a production binary, design D1)
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::{Credential, SecretsCrypto};
    use crate::audit::{AuditChannel, AuditOp, AuditResult, AuditSink, AuditSummary, AuditTail};
    use crate::error::{GrainError, Result};
    use crate::vault::crypto::{self, SecretBlock, SecretPayload, KEY_BYTES};

    /// Scratch directory for filesystem-backed tests.
    ///
    /// Prefers the OS temp directory (the repo-wide convention), and falls back
    /// to a unique directory under the workspace `target/` when the development
    /// sandbox denies writes outside the checkout. Both locations are temporary
    /// and never touch user data; the directory is removed on drop.
    pub(crate) struct TestDir {
        path: PathBuf,
        temp: Option<tempfile::TempDir>,
    }

    impl TestDir {
        pub(crate) fn new(name: &str) -> Self {
            if let Ok(temp) = tempfile::tempdir() {
                return Self {
                    path: temp.path().to_path_buf(),
                    temp: Some(temp),
                };
            }
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
            let base = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("..")
                .join("target")
                .join("test-scratch");
            std::fs::create_dir_all(&base).expect("create workspace test scratch dir");
            let path = base.join(format!("{name}-{}-{sequence}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create workspace test dir");
            Self { path, temp: None }
        }

        pub(crate) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            if self.temp.is_none() {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }
    }

    /// Credential/key-resolution failure to simulate without a real vault.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum FakeDenial {
        MissingVault,
        Locked,
        AuthDenied,
    }

    /// In-memory [`SecretsCrypto`] over the real landed `vault::crypto`
    /// primitives, so nonce freshness and AAD binding behave exactly like
    /// production; only credential resolution is faked.
    pub(crate) struct FakeCrypto {
        vault_id: String,
        dek: [u8; KEY_BYTES],
        denial: Option<FakeDenial>,
    }

    impl FakeCrypto {
        /// Fake vault with a deterministic test DEK and the given `vaultId`.
        pub(crate) fn new(vault_id: &str) -> Self {
            assert_eq!(
                vault_id.len(),
                crypto::VAULT_ID_HEX,
                "fake vaultId must be 32 hex chars"
            );
            Self {
                vault_id: vault_id.to_string(),
                dek: [0x5a; KEY_BYTES],
                denial: None,
            }
        }

        /// Simulate a missing vault / locked vault / rejected credential.
        pub(crate) fn denying(mut self, denial: FakeDenial) -> Self {
            self.denial = Some(denial);
            self
        }

        fn check(&self) -> Result<()> {
            match self.denial {
                None => Ok(()),
                // Same shape as the landed facade: missing vault is
                // `E_NOT_FOUND`/`vault_missing`, locked is
                // `E_AUTH`/`vault_locked`, invalid credential is
                // `E_AUTH`/`agent_credential`.
                Some(FakeDenial::MissingVault) => Err(GrainError::not_found(
                    "密码库未初始化，请先运行 grain vault init",
                )
                .with_reason("vault_missing")),
                Some(FakeDenial::Locked) => {
                    Err(GrainError::auth("密码库已锁定或未解锁").with_reason("vault_locked"))
                }
                Some(FakeDenial::AuthDenied) => {
                    Err(GrainError::auth("agent 凭据无效或已撤销").with_reason("agent_credential"))
                }
            }
        }
    }

    impl SecretsCrypto for FakeCrypto {
        fn vault_id(&self) -> Result<String> {
            self.check()?;
            Ok(self.vault_id.clone())
        }

        fn seal(
            &self,
            _credential: &Credential,
            rel_path: &str,
            payload: &SecretPayload,
        ) -> Result<SecretBlock> {
            self.check()?;
            crypto::seal_entry(&self.dek, &self.vault_id, rel_path, payload)
        }

        fn open(
            &self,
            _credential: &Credential,
            rel_path: &str,
            block: &SecretBlock,
        ) -> Result<SecretPayload> {
            self.check()?;
            crypto::open_entry(&self.dek, &self.vault_id, rel_path, block)
        }
    }

    /// One recorded audit append.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct RecordedAudit {
        pub(crate) channel: String,
        pub(crate) entry: String,
        pub(crate) op: AuditOp,
        pub(crate) result: AuditResult,
    }

    /// In-memory [`AuditSink`] used to prove the fail-closed consumption
    /// contract without touching a real audit file.
    pub(crate) struct FakeAuditSink {
        records: Mutex<Vec<RecordedAudit>>,
        fail: bool,
    }

    impl FakeAuditSink {
        pub(crate) fn recording() -> Self {
            Self {
                records: Mutex::new(Vec::new()),
                fail: false,
            }
        }

        /// Sink that behaves like an unwritable/corrupt audit file.
        pub(crate) fn failing() -> Self {
            Self {
                records: Mutex::new(Vec::new()),
                fail: true,
            }
        }

        pub(crate) fn records(&self) -> Vec<RecordedAudit> {
            self.records.lock().expect("audit fake mutex").clone()
        }
    }

    impl AuditSink for FakeAuditSink {
        fn append_read(
            &self,
            channel: AuditChannel,
            entry: &str,
            op: AuditOp,
            result: AuditResult,
        ) -> Result<()> {
            if self.fail {
                return Err(GrainError::io("审计日志不可写（fail-closed）"));
            }
            self.records
                .lock()
                .expect("audit fake mutex")
                .push(RecordedAudit {
                    channel: channel.to_wire(),
                    entry: entry.to_string(),
                    op,
                    result,
                });
            Ok(())
        }

        fn tail(&self, _limit: usize) -> Result<AuditTail> {
            Err(GrainError::unsupported("fake audit sink 不支持 tail"))
        }

        fn summary(&self, _since: Option<&str>) -> Result<AuditSummary> {
            Err(GrainError::unsupported("fake audit sink 不支持 summary"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{FakeAuditSink, FakeCrypto, FakeDenial, TestDir};
    use super::*;
    use crate::vault::crypto::SecretField;

    const PATH: &str = "secrets/github.md";

    fn vault_id() -> String {
        "ab".repeat(16)
    }

    fn payload() -> SecretPayload {
        SecretPayload::new(vec![
            SecretField::new("username", "alice"),
            SecretField::new("password", "s3cret-sentinel"),
        ])
    }

    fn assert_no_secret_leak(error: &GrainError) {
        for needle in ["alice", "s3cret-sentinel"] {
            assert!(!error.message.contains(needle), "{}", error.message);
        }
        assert_ne!(error.reason(), Some("vault_locked"));
    }

    /// Compile-time: the consumer trait is object-safe and the in-memory fake
    /// implements it; downstream engine tests can substitute the fake.
    #[test]
    fn trait_is_object_safe_and_fake_implements_it() {
        fn assert_secrets_crypto<T: SecretsCrypto + ?Sized>() {}
        assert_secrets_crypto::<FakeCrypto>();
        let fake = FakeCrypto::new(&vault_id());
        let _: &dyn SecretsCrypto = &fake;
    }

    #[test]
    fn fake_seal_uses_fresh_nonces_and_binds_aad() {
        let fake = FakeCrypto::new(&vault_id());
        let first = fake
            .seal(&Credential::HumanSession, PATH, &payload())
            .unwrap();
        let second = fake
            .seal(&Credential::HumanSession, PATH, &payload())
            .unwrap();
        assert_ne!(first.nonce, second.nonce);
        assert_ne!(first.data, second.data);
        assert_ne!(first.tag, second.tag);
        assert_eq!(
            fake.open(&Credential::HumanSession, PATH, &first).unwrap(),
            payload()
        );

        // A block bound to one path cannot be opened under another path.
        let error = fake
            .open(&Credential::HumanSession, "secrets/other.md", &first)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("secret_integrity"));
        assert_no_secret_leak(&error);

        // Nor under another vault id.
        let other = FakeCrypto::new(&"cd".repeat(16));
        let error = other
            .open(&Credential::HumanSession, PATH, &first)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert_eq!(error.reason(), Some("secret_integrity"));
    }

    #[test]
    fn vault_id_adapter_reports_missing_vault_as_auth() {
        let dir = TestDir::new("contracts-vault-id");
        let data = crate::layout::DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        let manager = VaultManager::open_readonly(&data, &crate::config::Settings::new()).unwrap();
        let error = vault_id_of(&manager).unwrap_err();
        assert_eq!(error.code, ErrorCode::Auth);
        assert!(error.message.contains("grain vault init"));
        assert_eq!(map_vault_error(error).code, ErrorCode::Auth);
    }

    #[test]
    fn missing_vault_and_invalid_credentials_map_to_auth_without_reason() {
        for denial in [
            FakeDenial::MissingVault,
            FakeDenial::Locked,
            FakeDenial::AuthDenied,
        ] {
            let fake = FakeCrypto::new(&vault_id()).denying(denial);
            let raw = fake.seal(&Credential::HumanSession, PATH, &payload());
            // Missing fake vault returns E_NOT_FOUND before sealing.
            let error = raw.expect_err("denial should have failed the seal");
            let classified = VaultAccessError::from_error(&error);
            assert!(
                matches!(
                    classified,
                    VaultAccessError::MissingVault
                        | VaultAccessError::Locked
                        | VaultAccessError::AuthDenied
                ),
                "{denial:?} -> {classified:?}"
            );
            let mapped = map_vault_error(error);
            assert_eq!(mapped.code, ErrorCode::Auth, "{denial:?}");
            assert_eq!(mapped.reason(), None, "E_AUTH must not carry a reason");
            assert_no_secret_leak(&mapped);
        }
    }

    #[test]
    fn every_vault_access_error_maps_to_the_documented_surface() {
        let cases = [
            (VaultAccessError::MissingVault, ErrorCode::Auth, None),
            (VaultAccessError::Locked, ErrorCode::Auth, None),
            (VaultAccessError::AuthDenied, ErrorCode::Auth, None),
            (
                VaultAccessError::RateLimited {
                    retry_after_secs: 60,
                },
                ErrorCode::Auth,
                None,
            ),
            (
                VaultAccessError::Integrity,
                ErrorCode::Io,
                Some("secret_integrity"),
            ),
            (VaultAccessError::Unsupported, ErrorCode::Unsupported, None),
            (
                VaultAccessError::Io("磁盘错误".to_string()),
                ErrorCode::Io,
                None,
            ),
        ];
        for (variant, code, reason) in cases {
            let error = variant.to_error();
            assert_eq!(error.code, code, "{variant:?}");
            assert_eq!(error.reason(), reason, "{variant:?}");
            assert_no_secret_leak(&error);
        }
        // Rate-limit messages stay actionable but never leak a label.
        assert!(VaultAccessError::RateLimited {
            retry_after_secs: 60
        }
        .to_error()
        .message
        .contains("60"));
    }

    #[test]
    fn from_error_classifies_landed_vault_errors() {
        let missing = GrainError::not_found("密码库未初始化").with_reason("vault_missing");
        assert_eq!(
            VaultAccessError::from_error(&missing),
            VaultAccessError::MissingVault
        );
        let locked = GrainError::auth("已锁定").with_reason("vault_locked");
        assert_eq!(
            VaultAccessError::from_error(&locked),
            VaultAccessError::Locked
        );
        let denied = GrainError::auth("凭据无效").with_reason("agent_credential");
        assert_eq!(
            VaultAccessError::from_error(&denied),
            VaultAccessError::AuthDenied
        );
        // Landed throttling is folded into the generic invalid-credential
        // error; it is intentionally indistinguishable from AuthDenied.
        assert_eq!(
            VaultAccessError::from_error(&denied),
            VaultAccessError::AuthDenied
        );
        let integrity = GrainError::io_reason("secret_integrity", "密文校验失败");
        assert_eq!(
            VaultAccessError::from_error(&integrity),
            VaultAccessError::Integrity
        );
        let io = GrainError::io_reason("secret_read", "读取失败");
        assert_eq!(
            VaultAccessError::from_error(&io),
            VaultAccessError::Io("读取失败".to_string())
        );
        let unsupported = GrainError::unsupported("版本过高");
        assert_eq!(
            VaultAccessError::from_error(&unsupported),
            VaultAccessError::Unsupported
        );
    }

    #[test]
    fn map_vault_error_passes_through_caller_validation_and_integrity() {
        let invalid = GrainError::invalid_field("path", "路径越界");
        let mapped = map_vault_error(invalid.clone());
        assert_eq!(mapped.code, ErrorCode::Invalid);
        assert_eq!(mapped.message, invalid.message);
        let integrity = GrainError::io_reason("secret_integrity", "密文校验失败");
        assert_eq!(
            map_vault_error(integrity).reason(),
            Some("secret_integrity")
        );
        let unsupported = GrainError::unsupported("v2");
        assert_eq!(map_vault_error(unsupported).code, ErrorCode::Unsupported);
    }

    #[test]
    fn audit_is_fail_closed_before_plaintext() {
        let sink = FakeAuditSink::recording();
        audit_plaintext_read(&sink, AuditChannel::Cli, PATH, crate::audit::AuditOp::Read).unwrap();
        let records = sink.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].channel, "cli");
        assert_eq!(records[0].entry, PATH);
        assert_eq!(records[0].op, crate::audit::AuditOp::Read);

        let agent = AuditChannel::agent("ci").unwrap();
        audit_plaintext_read(&sink, agent, PATH, crate::audit::AuditOp::Resolve).unwrap();
        assert_eq!(sink.records()[1].channel, "mcp-agent-ci");

        let failing = FakeAuditSink::failing();
        let error = audit_plaintext_read(
            &failing,
            AuditChannel::Mcp,
            PATH,
            crate::audit::AuditOp::Resolve,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::Io);
        assert!(failing.records().is_empty());
    }
}
