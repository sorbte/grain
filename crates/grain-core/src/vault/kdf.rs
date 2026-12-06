//! KDF layer for the vault (`docs/architecture.md` §5.13, §8.2, §9.2).
//!
//! * `argon2id`: production parameters `m=65536 KiB, t=3, p=1, salt 16 B,
//!   output 32 B`, recorded inside each password wrap;
//! * `raw`: 32 B recovery code / agent authorization code used directly;
//! * `hkdf-sha256`: 32 B keyfile key + 16 B salt, `info=grain:v1:keyfile`.
//!
//! **Reader-side limits are validated before any derivation** (`m <= 1 GiB`,
//! `t <= 64`, `p <= 64`, `m >= 8p`, salt exactly 16 B, output 32 B) so a
//! replaced malicious wrap cannot trigger a memory/CPU denial of service.
//!
//! A [`SingleFlight`] queue serializes `init`/`unlock`/`passwd` derivations: at
//! most one argon2 computation runs at a time per `VaultManager`. Core is
//! synchronous; the daemon must run these calls on a blocking thread
//! (`spawn_blocking`) so the async runtime is never blocked.

use std::sync::Mutex;

use argon2::{Algorithm, Argon2, Params, Version};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::error::{ErrorContext, GrainError, Result};

use super::crypto::{decode_b64, KEY_BYTES, SALT_BYTES};
use super::format::KdfSpec;

/// Production argon2id memory cost (`m`), in KiB: 64 MiB.
pub const ARGON2_M_KIB: u32 = 65_536;
/// Production argon2id iterations.
pub const ARGON2_T: u32 = 3;
/// Production argon2id parallelism.
pub const ARGON2_P: u32 = 1;
/// Reader-side maximum argon2id memory cost: 1 GiB.
pub const ARGON2_MAX_M_KIB: u32 = 1_048_576;
/// Reader-side maximum argon2id iterations.
pub const ARGON2_MAX_T: u32 = 64;
/// Reader-side maximum argon2id parallelism.
pub const ARGON2_MAX_P: u32 = 64;
/// Derived KEK length.
pub const KEK_BYTES: usize = KEY_BYTES;
/// HKDF `info` string for keyfiles (`§5.13`).
pub const KEYFILE_HKDF_INFO: &str = "grain:v1:keyfile";

/// Debug-build-only KDF cost hook: `GRAIN_TEST_VAULT_KDF=low` lowers the
/// parameters used for *new* wraps so daemon/CLI end-to-end tests stay fast
/// (design D13 test hook). Release builds always use the fixed production
/// parameters, and reading a wrap always honors its recorded parameters.
pub const KDF_TEST_ENV: &str = "GRAIN_TEST_VAULT_KDF";

#[cfg(debug_assertions)]
fn test_low_cost_requested() -> bool {
    std::env::var(KDF_TEST_ENV)
        .map(|value| value == "low")
        .unwrap_or(false)
}

/// Argon2id parameters as recorded in a password wrap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Argon2idParams {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
    pub salt: [u8; SALT_BYTES],
}

impl Argon2idParams {
    /// The fixed production parameters (`§8.2`).
    pub fn production(salt: [u8; SALT_BYTES]) -> Self {
        Self {
            m_kib: ARGON2_M_KIB,
            t: ARGON2_T,
            p: ARGON2_P,
            salt,
        }
    }

    /// Parameters used when *creating* a new password wrap.
    ///
    /// Production builds are pinned to [`Self::production`]. Unit tests (and,
    /// in debug builds, daemon/CLI tests with `GRAIN_TEST_VAULT_KDF=low`) use
    /// cheap parameters that are still validated through the same reader-side
    /// limits; the opt-in slow test exercises the real production parameters.
    pub fn for_new_wrap(salt: [u8; SALT_BYTES]) -> Self {
        #[cfg(debug_assertions)]
        {
            if cfg!(test) || test_low_cost_requested() {
                return Self {
                    m_kib: 64,
                    t: 1,
                    p: 1,
                    salt,
                };
            }
        }
        Self::production(salt)
    }

    /// Validate the reader-side limits before deriving.
    pub fn validate(&self) -> Result<()> {
        validate_argon2_params(self.m_kib, self.t, self.p, &self.salt, KEK_BYTES)
    }

    /// Render the recorded `kdf` block.
    pub fn to_spec(&self) -> KdfSpec {
        KdfSpec::Argon2id {
            m: self.m_kib,
            t: self.t,
            p: self.p,
            salt: super::crypto::encode_b64(&self.salt),
        }
    }

    /// Parse a recorded `kdf` block into parameters (structure only; call
    /// [`Self::validate`] before deriving).
    pub fn from_spec(spec: &KdfSpec) -> Result<Self> {
        let KdfSpec::Argon2id { m, t, p, salt } = spec else {
            return Err(invalid_kdf(format!(
                "凭据类型与 KDF {} 不匹配",
                spec.algo()
            )));
        };
        let salt_bytes = decode_b64("kdf.salt", salt, SALT_BYTES)?;
        let mut salt_array = [0u8; SALT_BYTES];
        salt_array.copy_from_slice(&salt_bytes);
        Ok(Self {
            m_kib: *m,
            t: *t,
            p: *p,
            salt: salt_array,
        })
    }
}

fn invalid_kdf(message: impl Into<String>) -> GrainError {
    GrainError::new(crate::error::ErrorCode::Invalid, message).with_context(ErrorContext {
        field: Some("kdf".to_string()),
        reason: Some("invalid_kdf_params".to_string()),
        ..Default::default()
    })
}

/// Validate argon2id parameters against the §5.13 reader-side limits without
/// performing any derivation.
pub fn validate_argon2_params(
    m_kib: u32,
    t: u32,
    p: u32,
    salt: &[u8],
    output_len: usize,
) -> Result<()> {
    if salt.len() != SALT_BYTES {
        return Err(invalid_kdf(format!(
            "argon2id salt 必须恰好 {SALT_BYTES} 字节，实际 {} 字节",
            salt.len()
        )));
    }
    if output_len != KEK_BYTES {
        return Err(invalid_kdf(format!(
            "argon2id 输出必须恰好 {KEK_BYTES} 字节，实际 {output_len} 字节"
        )));
    }
    if m_kib < 8 {
        return Err(invalid_kdf("argon2id m 必须 >= 8 KiB"));
    }
    if m_kib > ARGON2_MAX_M_KIB {
        return Err(invalid_kdf(format!(
            "argon2id m 超过上限 {ARGON2_MAX_M_KIB} KiB（1 GiB）"
        )));
    }
    if t > ARGON2_MAX_T {
        return Err(invalid_kdf(format!("argon2id t 超过上限 {ARGON2_MAX_T}")));
    }
    if p > ARGON2_MAX_P {
        return Err(invalid_kdf(format!("argon2id p 超过上限 {ARGON2_MAX_P}")));
    }
    if m_kib < p.saturating_mul(8) {
        return Err(invalid_kdf(format!(
            "argon2id 必须满足 m >= 8p（m={m_kib}, p={p}）"
        )));
    }
    Ok(())
}

/// Validate a recorded `kdf` block (structure + reader-side limits) before any
/// derivation. The caller MUST invoke this for every wrap *before* attempting a
/// derive, so an over-limit wrap is rejected fast and bounded.
pub fn validate_kdf_spec(spec: &KdfSpec) -> Result<()> {
    match spec {
        KdfSpec::Argon2id { m, t, p, salt } => {
            let salt = decode_b64("kdf.salt", salt, SALT_BYTES)?;
            validate_argon2_params(*m, *t, *p, &salt, KEK_BYTES)
        }
        KdfSpec::Raw => Ok(()),
        KdfSpec::HkdfSha256 { salt, info } => {
            if info != KEYFILE_HKDF_INFO {
                return Err(invalid_kdf(format!(
                    "keyfile HKDF info 必须是 \"{KEYFILE_HKDF_INFO}\""
                )));
            }
            decode_b64("kdf.salt", salt, SALT_BYTES)?;
            Ok(())
        }
    }
}

/// Origin of a KEK.
#[derive(Debug, Clone, Copy)]
pub enum KekSource<'a> {
    /// Human password (argon2id).
    Password(&'a str),
    /// Raw 32 B recovery code or agent authorization code.
    Raw(&'a [u8; KEY_BYTES]),
    /// 32 B keyfile key (HKDF salt comes from the wrap).
    KeyfileKey(&'a [u8; KEY_BYTES]),
}

/// Derive the KEK for `spec` from `source`, validating the spec and matching
/// the credential type first. No argon2 computation starts unless validation
/// passed.
pub fn derive_kek(source: KekSource<'_>, spec: &KdfSpec) -> Result<Zeroizing<[u8; KEK_BYTES]>> {
    validate_kdf_spec(spec)?;
    match (source, spec) {
        (KekSource::Password(password), KdfSpec::Argon2id { .. }) => {
            let params = Argon2idParams::from_spec(spec)?;
            derive_argon2id(password, &params)
        }
        (KekSource::Raw(material), KdfSpec::Raw) => Ok(Zeroizing::new(*material)),
        (KekSource::KeyfileKey(key), KdfSpec::HkdfSha256 { salt, .. }) => {
            let salt_bytes = decode_b64("kdf.salt", salt, SALT_BYTES)?;
            let mut salt = [0u8; SALT_BYTES];
            salt.copy_from_slice(&salt_bytes);
            derive_keyfile(key, &salt, KEYFILE_HKDF_INFO)
        }
        _ => Err(invalid_kdf(format!(
            "凭据类型与 KDF {} 不匹配",
            spec.algo()
        ))),
    }
}

/// Derive a 32 B KEK with argon2id and the recorded parameters.
///
/// The parameters are validated first; a failed validation returns
/// `E_INVALID` **without** calling argon2.
pub fn derive_argon2id(
    password: &str,
    params: &Argon2idParams,
) -> Result<Zeroizing<[u8; KEK_BYTES]>> {
    params.validate()?;
    record_argon2_call();
    let argon_params = Params::new(params.m_kib, params.t, params.p, Some(KEK_BYTES))
        .map_err(|_| invalid_kdf("argon2id 参数无法构造"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, argon_params);
    let mut output = Zeroizing::new([0u8; KEK_BYTES]);
    argon2
        .hash_password_into(password.as_bytes(), &params.salt, output.as_mut())
        .map_err(|_| GrainError::io_reason("kdf_failure", "argon2id 派生失败"))?;
    Ok(output)
}

/// Derive a 32 B KEK from keyfile material with HKDF-SHA256 (§8.2).
pub fn derive_keyfile(
    key: &[u8; KEY_BYTES],
    salt: &[u8; SALT_BYTES],
    info: &str,
) -> Result<Zeroizing<[u8; KEK_BYTES]>> {
    if info != KEYFILE_HKDF_INFO {
        return Err(invalid_kdf(format!(
            "keyfile HKDF info 必须是 \"{KEYFILE_HKDF_INFO}\""
        )));
    }
    let hkdf = Hkdf::<Sha256>::new(Some(salt), key);
    let mut output = Zeroizing::new([0u8; KEK_BYTES]);
    hkdf.expand(info.as_bytes(), output.as_mut())
        .map_err(|_| GrainError::io_reason("kdf_failure", "HKDF-SHA256 派生失败"))?;
    Ok(output)
}

// ---------------------------------------------------------------------------
// Single-flight derivation queue
// ---------------------------------------------------------------------------

/// Serializes KDF derivations: `init`, `unlock` and `passwd` share one queue so
/// at most one argon2 computation runs at a time (§6.6, §9.2).
///
/// The queue is a plain blocking mutex because core is synchronous; the daemon
/// runs this on a blocking thread. Poisoning is recovered so a panicking test
/// task cannot wedge the vault.
#[derive(Debug, Default)]
pub struct SingleFlight {
    gate: Mutex<()>,
}

impl SingleFlight {
    pub fn new() -> Self {
        Self::default()
    }

    /// Run `task` while holding the exclusive derivation slot.
    pub fn run<T>(&self, task: impl FnOnce() -> T) -> T {
        let guard = match self.gate.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let result = task();
        drop(guard);
        result
    }

    /// Number of queued/running derivations (test instrumentation).
    #[cfg(test)]
    pub fn try_lock_free(&self) -> bool {
        self.gate.try_lock().is_ok()
    }
}

// ---------------------------------------------------------------------------
// Test-only instrumentation: prove over-limit parameters never reach argon2
// ---------------------------------------------------------------------------

#[cfg(test)]
thread_local! {
    static ARGON2_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn record_argon2_call() {
    ARGON2_CALLS.with(|calls| calls.set(calls.get() + 1));
}

#[cfg(not(test))]
fn record_argon2_call() {}

#[cfg(test)]
fn argon2_call_count() -> u64 {
    ARGON2_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn reset_argon2_call_count() {
    ARGON2_CALLS.with(|calls| calls.set(0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn spec(m: u32, t: u32, p: u32, salt: [u8; SALT_BYTES]) -> KdfSpec {
        KdfSpec::Argon2id {
            m,
            t,
            p,
            salt: super::super::crypto::encode_b64(&salt),
        }
    }

    #[test]
    fn over_limit_params_are_rejected_without_calling_argon2() {
        reset_argon2_call_count();
        let salt = [1u8; SALT_BYTES];
        let cases = [
            // m > 1 GiB
            (4_194_304u32, 3u32, 1u32),
            // t > 64
            (65_536, 65, 1),
            // p > 64
            (65_536, 3, 65),
            // m < 8p
            (8, 3, 2),
        ];
        for (m, t, p) in cases {
            let error = derive_kek(
                KekSource::Password("correct horse battery"),
                &spec(m, t, p, salt),
            )
            .unwrap_err();
            assert_eq!(
                error.code,
                crate::error::ErrorCode::Invalid,
                "m={m} t={t} p={p}"
            );
            assert_eq!(error.reason(), Some("invalid_kdf_params"));
        }
        // Wrong salt length / output length are also rejected before derivation.
        let bad_salt = KdfSpec::Argon2id {
            m: 65_536,
            t: 3,
            p: 1,
            salt: super::super::crypto::encode_b64(&[1u8; SALT_BYTES - 1]),
        };
        assert_eq!(
            derive_kek(KekSource::Password("correct horse battery"), &bad_salt)
                .unwrap_err()
                .code,
            crate::error::ErrorCode::Invalid
        );
        assert!(validate_argon2_params(65_536, 3, 1, &salt, 31).is_err());
        assert!(validate_argon2_params(65_536, 3, 1, &salt, 32).is_ok());
        assert_eq!(argon2_call_count(), 0, "no argon2 call may happen");
    }

    #[test]
    fn valid_recorded_params_are_honored() {
        reset_argon2_call_count();
        let salt = [2u8; SALT_BYTES];
        // Cheap but valid recorded parameters are honored (m=1024,t=1,p=1).
        let low = derive_kek(
            KekSource::Password("correct horse battery"),
            &spec(1024, 1, 1, salt),
        )
        .unwrap();
        let other = derive_kek(
            KekSource::Password("correct horse battery"),
            &spec(2048, 1, 1, salt),
        )
        .unwrap();
        assert_ne!(
            *low, *other,
            "recorded parameters must drive the derivation"
        );
        assert_eq!(argon2_call_count(), 2);
        // Same parameters + password + salt are deterministic.
        let again = derive_kek(
            KekSource::Password("correct horse battery"),
            &spec(1024, 1, 1, salt),
        )
        .unwrap();
        assert_eq!(*low, *again);
        // A different password yields a different KEK.
        let wrong = derive_kek(
            KekSource::Password("correct horse batteru"),
            &spec(1024, 1, 1, salt),
        )
        .unwrap();
        assert_ne!(*low, *wrong);
    }

    #[test]
    fn production_parameters_are_the_documented_ones() {
        let salt = [3u8; SALT_BYTES];
        let params = Argon2idParams::production(salt);
        assert_eq!(params.m_kib, 65_536);
        assert_eq!(params.t, 3);
        assert_eq!(params.p, 1);
        assert_eq!(params.salt, salt);
        assert!(params.validate().is_ok());
        let spec = params.to_spec();
        assert_eq!(Argon2idParams::from_spec(&spec).unwrap(), params);
        assert!(validate_kdf_spec(&spec).is_ok());
    }

    /// Opt-in slow test covering the real production parameters (64 MiB × 3
    /// passes; a debug build takes seconds). Run with:
    /// `GRAIN_TEST_SLOW_KDF=1 cargo test -p grain-core vault::kdf`.
    #[test]
    fn production_argon2id_derives_and_is_deterministic() {
        if std::env::var("GRAIN_TEST_SLOW_KDF").as_deref() != Ok("1") {
            return;
        }
        reset_argon2_call_count();
        let params = Argon2idParams::production([9u8; SALT_BYTES]);
        assert!(params.validate().is_ok());
        let first = derive_argon2id("correct horse battery staple", &params).unwrap();
        let second = derive_argon2id("correct horse battery staple", &params).unwrap();
        assert_eq!(*first, *second);
        assert_eq!(argon2_call_count(), 2);
    }

    #[test]
    fn hkdf_fields_are_validated_and_derivation_is_deterministic() {
        let salt = [4u8; SALT_BYTES];
        let key = [5u8; KEY_BYTES];
        let bad_info = KdfSpec::HkdfSha256 {
            salt: super::super::crypto::encode_b64(&salt),
            info: "grain:v1:other".to_string(),
        };
        assert_eq!(
            validate_kdf_spec(&bad_info).unwrap_err().code,
            crate::error::ErrorCode::Invalid
        );
        let bad_salt = KdfSpec::HkdfSha256 {
            salt: super::super::crypto::encode_b64(&[4u8; 15]),
            info: KEYFILE_HKDF_INFO.to_string(),
        };
        assert!(validate_kdf_spec(&bad_salt).is_err());

        let good = KdfSpec::HkdfSha256 {
            salt: super::super::crypto::encode_b64(&salt),
            info: KEYFILE_HKDF_INFO.to_string(),
        };
        let first = derive_kek(KekSource::KeyfileKey(&key), &good).unwrap();
        let second = derive_kek(KekSource::KeyfileKey(&key), &good).unwrap();
        assert_eq!(*first, *second);
        // A different password/raw source cannot be paired with hkdf.
        assert!(derive_kek(KekSource::Password("correct horse battery"), &good).is_err());
    }

    #[test]
    fn raw_variants_copy_the_material_unchanged() {
        let material = [6u8; KEY_BYTES];
        let kek = derive_kek(KekSource::Raw(&material), &KdfSpec::Raw).unwrap();
        assert_eq!(*kek, material);
        // Raw source cannot be paired with argon2id.
        assert!(derive_kek(
            KekSource::Raw(&material),
            &spec(1024, 1, 1, [1u8; SALT_BYTES])
        )
        .is_err());
    }

    #[test]
    fn single_flight_serializes_concurrent_derivations() {
        let flight = Arc::new(SingleFlight::new());
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let flight = Arc::clone(&flight);
                let active = Arc::clone(&active);
                let max_active = Arc::clone(&max_active);
                let completed = Arc::clone(&completed);
                scope.spawn(move || {
                    flight.run(|| {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_active.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                    completed.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(completed.load(Ordering::SeqCst), 4);
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "derivations must never overlap"
        );
        // The slot is free again once every task completed.
        assert!(flight.try_lock_free());
    }
}
