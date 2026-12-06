//! Key hierarchy: wrapping the vault DEK with a KEK (`docs/architecture.md`
//! §8.2, design D4).
//!
//! The implementation lives in [`super::crypto`] and [`super::kdf`]; this module
//! re-exports the public wrapping surface and hosts its tests:
//!
//! * `KEK = argon2id(password) | raw(recovery/agent code) | HKDF-SHA256(keyfile)`;
//! * `wrap = AES-256-GCM(KEK, 12 B nonce)` over the 32 B DEK, 16 B tag detached.

pub use super::crypto::{unwrap_dek, wrap_dek, WrappedDek};
pub use super::format::{KdfSpec, WrapType};
pub use super::kdf::{
    derive_kek, derive_keyfile, validate_kdf_spec, Argon2idParams, KekSource, KEYFILE_HKDF_INFO,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::vault::crypto::{encode_b64, random_array, RECOVERY_BYTES, SALT_BYTES};

    fn dek() -> [u8; 32] {
        [9u8; 32]
    }

    fn cheap_password_params() -> Argon2idParams {
        // Test-only cheap parameters, still validated by the same reader limits.
        Argon2idParams {
            m_kib: 1024,
            t: 1,
            p: 1,
            salt: [3u8; SALT_BYTES],
        }
    }

    #[test]
    fn every_credential_type_unwraps_the_same_dek() {
        let dek = dek();
        // Password (argon2id).
        let params = cheap_password_params();
        let password_kek = derive_kek(
            KekSource::Password("correct horse battery staple"),
            &params.to_spec(),
        )
        .unwrap();
        let password_wrap = wrap_dek(&password_kek, &dek).unwrap();
        // Recovery code (raw 32 B).
        let recovery: [u8; RECOVERY_BYTES] = random_array();
        let recovery_kek = derive_kek(KekSource::Raw(&recovery), &KdfSpec::Raw).unwrap();
        let recovery_wrap = wrap_dek(&recovery_kek, &dek).unwrap();
        // Keyfile (HKDF-SHA256 with 16 B salt from the keyfile).
        let keyfile_key: [u8; 32] = random_array();
        let keyfile_salt: [u8; SALT_BYTES] = random_array();
        let keyfile_spec = KdfSpec::HkdfSha256 {
            salt: encode_b64(&keyfile_salt),
            info: KEYFILE_HKDF_INFO.to_string(),
        };
        let keyfile_kek = derive_kek(KekSource::KeyfileKey(&keyfile_key), &keyfile_spec).unwrap();
        let keyfile_wrap = wrap_dek(&keyfile_kek, &dek).unwrap();

        for (kek, wrapped) in [
            (&password_kek, &password_wrap),
            (&recovery_kek, &recovery_wrap),
            (&keyfile_kek, &keyfile_wrap),
        ] {
            let unwrapped = unwrap_dek(kek, &wrapped.nonce, &wrapped.data, &wrapped.tag).unwrap();
            assert_eq!(*unwrapped, dek);
        }
    }

    #[test]
    fn wrapped_dek_parts_have_the_documented_sizes() {
        let wrapped = wrap_dek(&[1u8; 32], &dek()).unwrap();
        assert_eq!(wrapped.nonce.len(), 12);
        assert_eq!(wrapped.data.len(), 32);
        assert_eq!(wrapped.tag.len(), 16);
        // A fresh nonce per wrap.
        let another = wrap_dek(&[1u8; 32], &dek()).unwrap();
        assert_ne!(wrapped.nonce, another.nonce);
        assert_ne!(wrapped.data, another.data);
    }

    #[test]
    fn wrong_kek_and_tampered_wrap_are_auth_failures() {
        let wrapped = wrap_dek(&[1u8; 32], &dek()).unwrap();
        let error =
            unwrap_dek(&[2u8; 32], &wrapped.nonce, &wrapped.data, &wrapped.tag).unwrap_err();
        assert_eq!(error.code, ErrorCode::Auth);
        assert_eq!(error.reason(), Some("credential_mismatch"));
        // The failure message never contains key material.
        assert!(!error.message.contains("09, 09"));

        let mut tampered_data = wrapped.clone();
        tampered_data.data[0] ^= 0xff;
        assert_eq!(
            unwrap_dek(
                &[1u8; 32],
                &tampered_data.nonce,
                &tampered_data.data,
                &tampered_data.tag
            )
            .unwrap_err()
            .code,
            ErrorCode::Auth
        );
        let mut tampered_tag = wrapped.clone();
        tampered_tag.tag[15] ^= 0xff;
        assert_eq!(
            unwrap_dek(
                &[1u8; 32],
                &tampered_tag.nonce,
                &tampered_tag.data,
                &tampered_tag.tag
            )
            .unwrap_err()
            .code,
            ErrorCode::Auth
        );
        // A truncated wrapped DEK is rejected rather than silently accepted.
        assert!(unwrap_dek(
            &[1u8; 32],
            &wrapped.nonce,
            &wrapped.data[..16],
            &wrapped.tag
        )
        .is_err());
    }

    #[test]
    fn multiple_wraps_of_one_type_share_the_dek() {
        // An interrupted `passwd` can leave two valid password wraps; both must
        // unwrap the same DEK.
        let dek = dek();
        let old_params = cheap_password_params();
        let new_params = Argon2idParams {
            m_kib: 2048,
            t: 1,
            p: 1,
            salt: [4u8; SALT_BYTES],
        };
        let old_kek = derive_kek(
            KekSource::Password("old password value"),
            &old_params.to_spec(),
        )
        .unwrap();
        let new_kek = derive_kek(
            KekSource::Password("new password value"),
            &new_params.to_spec(),
        )
        .unwrap();
        let old_wrap = wrap_dek(&old_kek, &dek).unwrap();
        let new_wrap = wrap_dek(&new_kek, &dek).unwrap();
        for (kek, wrapped) in [(&old_kek, &old_wrap), (&new_kek, &new_wrap)] {
            assert_eq!(
                *unwrap_dek(kek, &wrapped.nonce, &wrapped.data, &wrapped.tag).unwrap(),
                dek
            );
        }
        // The old password cannot open the new wrap and vice versa.
        assert!(unwrap_dek(&old_kek, &new_wrap.nonce, &new_wrap.data, &new_wrap.tag).is_err());
    }

    #[test]
    fn recorded_kdf_limits_are_validated_before_derivation() {
        // Over-limit recorded parameters are rejected as invalid (the kdf module
        // proves the rejection happens before argon2 runs).
        let spec = KdfSpec::Argon2id {
            m: u32::MAX,
            t: 3,
            p: 1,
            salt: encode_b64(&[1u8; SALT_BYTES]),
        };
        let error = derive_kek(KekSource::Password("correct horse battery"), &spec).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        assert_eq!(error.reason(), Some("invalid_kdf_params"));
        assert!(validate_kdf_spec(&spec).is_err());
    }

    #[test]
    fn wrap_type_must_match_the_kdf_variant() {
        for (wrap_type, kdf) in [
            (WrapType::Password, KdfSpec::Raw),
            (
                WrapType::Recovery,
                KdfSpec::HkdfSha256 {
                    salt: encode_b64(&[0u8; SALT_BYTES]),
                    info: KEYFILE_HKDF_INFO.to_string(),
                },
            ),
            (WrapType::Keyfile, KdfSpec::Raw),
            (
                WrapType::Agent,
                KdfSpec::Argon2id {
                    m: 1024,
                    t: 1,
                    p: 1,
                    salt: encode_b64(&[0u8; SALT_BYTES]),
                },
            ),
        ] {
            assert!(
                !wrap_type.accepts(&kdf),
                "{wrap_type:?} must reject {kdf:?}"
            );
        }
        assert!(
            WrapType::Password.accepts(&Argon2idParams::production([0u8; SALT_BYTES]).to_spec())
        );
        assert!(WrapType::Recovery.accepts(&KdfSpec::Raw));
        assert!(WrapType::Agent.accepts(&KdfSpec::Raw));
    }
}
