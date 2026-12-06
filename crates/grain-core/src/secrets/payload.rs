//! Decrypted payload v1 validation (`docs/architecture.md` §5.3).
//!
//! The plaintext payload is UTF-8 JSON
//! `{"v":1,"fields":[{"key":"...","value":"..."}]}` with an ordered, non-empty
//! `fields` array. Every `key` matches `^[a-z][a-z0-9_-]{0,63}$` and is unique;
//! each value is at most 8 KiB and the whole serialized payload at most 16 KiB.
//!
//! The limits live in [`crate::constants`] as the single source of truth
//! (`p1-secrets-agent` task 2.2) and the verdict is cross-checked against the
//! landed `vault::crypto::SecretPayload::validate` in tests so the two
//! definitions cannot silently drift.
//!
//! Error contract (design D11): a schema/limit violation is `E_INVALID` with
//! `context.field`, a `v` above 1 is `E_UNSUPPORTED`, and malformed/Non-UTF-8
//! JSON encountered while *reading* a decrypted payload is
//! `E_IO`/`secret_integrity`. Validation is pure: it never touches the
//! filesystem, the authority database or the vault, so a rejected write leaves
//! zero changes.

use std::collections::HashSet;

use crate::constants::{
    SECRET_FORMAT_VERSION, SECRET_MAX_FIELD_KEY_CHARS, SECRET_MAX_FIELD_VALUE_BYTES,
    SECRET_MAX_PAYLOAD_BYTES,
};
use crate::error::{GrainError, Result};
use crate::vault::crypto::SecretPayload;

/// `^[a-z][a-z0-9_-]{0,63}$` without a regex dependency.
pub fn is_valid_field_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    let mut len = 1usize;
    for ch in chars {
        if !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-') {
            return false;
        }
        len += 1;
        if len > SECRET_MAX_FIELD_KEY_CHARS {
            return false;
        }
    }
    true
}

/// Validate a payload against the v1 contract before any write.
///
/// Order: version → non-empty ordered fields → per-field key/uniqueness/value
/// limit → whole-payload limit. A future payload version is `E_UNSUPPORTED`;
/// every other violation is `E_INVALID` carrying `context.field`.
pub fn validate_payload(payload: &SecretPayload) -> Result<()> {
    if payload.v > SECRET_FORMAT_VERSION {
        return Err(GrainError::unsupported(format!(
            "密码条目载荷版本 {} 不受支持",
            payload.v
        )));
    }
    if payload.v != SECRET_FORMAT_VERSION {
        return Err(crate::secrets::invalid_field(
            "v",
            format!("密码条目载荷版本 {} 非法", payload.v),
        ));
    }
    if payload.fields.is_empty() {
        return Err(crate::secrets::invalid_field(
            "fields",
            "密码条目至少需要 1 个字段",
        ));
    }

    let mut keys: HashSet<&str> = HashSet::with_capacity(payload.fields.len());
    for (index, field) in payload.fields.iter().enumerate() {
        // Do not echo the key/value here: field content must stay inside the
        // encrypted payload (§5.3) and must never appear in errors (§8.7).
        if !is_valid_field_key(&field.key) {
            return Err(crate::secrets::invalid_field_with_reason(
                format!("fields[{index}].key"),
                format!(
                    "第 {} 个字段 key 非法：必须匹配 ^[a-z][a-z0-9_-]{{0,63}}$",
                    index + 1
                ),
                "invalid_field_key",
            ));
        }
        if !keys.insert(field.key.as_str()) {
            return Err(crate::secrets::invalid_field_with_reason(
                format!("fields[{index}].key"),
                format!("第 {} 个字段 key 与前面的字段重复", index + 1),
                "duplicate_field_key",
            ));
        }
        if field.value.len() > SECRET_MAX_FIELD_VALUE_BYTES {
            return Err(crate::secrets::invalid_field_with_reason(
                format!("fields[{index}].value"),
                format!(
                    "第 {} 个字段的值最多 {SECRET_MAX_FIELD_VALUE_BYTES} 字节，实际 {} 字节",
                    index + 1,
                    field.value.len()
                ),
                "size_limit",
            ));
        }
    }

    let serialized = serialize(payload)?;
    if serialized.len() > SECRET_MAX_PAYLOAD_BYTES {
        return Err(crate::secrets::invalid_field_with_reason(
            "payload",
            format!(
                "密码条目载荷最多 {SECRET_MAX_PAYLOAD_BYTES} 字节，实际 {} 字节",
                serialized.len()
            ),
            "size_limit",
        ));
    }
    Ok(())
}

/// Validate and serialize a payload to the canonical v1 JSON bytes.
pub fn payload_to_json(payload: &SecretPayload) -> Result<Vec<u8>> {
    validate_payload(payload)?;
    serialize(payload)
}

/// Parse and validate a decrypted payload.
///
/// Non-UTF-8/malformed JSON is an integrity failure (`E_IO` +
/// `secret_integrity`: the bytes were authenticated but are not a v1 payload);
/// schema violations keep the `E_INVALID`/`E_UNSUPPORTED` contract.
pub fn parse_payload_json(bytes: &[u8]) -> Result<SecretPayload> {
    let payload: SecretPayload = serde_json::from_slice(bytes)
        .map_err(|_| crate::secrets::secret_integrity("密码条目载荷损坏，无法解析为 UTF-8 JSON"))?;
    validate_payload(&payload)?;
    Ok(payload)
}

/// Serialize without re-running the full validation (the caller has validated).
fn serialize(payload: &SecretPayload) -> Result<Vec<u8>> {
    serde_json::to_vec(payload).map_err(|error| {
        GrainError::io_reason("secret_payload", format!("密码条目载荷序列化失败：{error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::vault::crypto::SecretField;
    use crate::vault::crypto::{
        MAX_FIELD_KEY_CHARS as VAULT_MAX_FIELD_KEY_CHARS,
        MAX_FIELD_VALUE_BYTES as VAULT_MAX_FIELD_VALUE_BYTES,
        MAX_PAYLOAD_BYTES as VAULT_MAX_PAYLOAD_BYTES,
        SECRET_FORMAT_VERSION as VAULT_SECRET_FORMAT_VERSION,
    };

    fn payload(fields: Vec<(&str, &str)>) -> SecretPayload {
        SecretPayload::new(
            fields
                .into_iter()
                .map(|(key, value)| SecretField::new(key, value))
                .collect(),
        )
    }

    fn assert_invalid(error: GrainError, field: &str) {
        assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
        let context = error.context().unwrap_or_else(|| {
            panic!("E_INVALID must carry context.field ({field})");
        });
        assert_eq!(context.field.as_deref(), Some(field));
    }

    /// The landed vault primitives encode the same contract; assert equal
    /// constants and equal verdicts so a change on either side is caught.
    #[test]
    fn limits_match_the_landed_vault_contract() {
        assert_eq!(SECRET_FORMAT_VERSION, VAULT_SECRET_FORMAT_VERSION);
        assert_eq!(SECRET_MAX_FIELD_VALUE_BYTES, VAULT_MAX_FIELD_VALUE_BYTES);
        assert_eq!(SECRET_MAX_PAYLOAD_BYTES, VAULT_MAX_PAYLOAD_BYTES);
        assert_eq!(SECRET_MAX_FIELD_KEY_CHARS, VAULT_MAX_FIELD_KEY_CHARS);
        assert_eq!(
            SECRET_MAX_FIELD_VALUE_BYTES,
            crate::constants::SECRET_MAX_FIELD_VALUE_BYTES
        );
    }

    #[test]
    fn valid_payload_preserves_field_order() {
        let value = payload(vec![
            ("username", "alice"),
            ("password", "s3cret"),
            ("url", "https://example.test"),
        ]);
        validate_payload(&value).unwrap();
        let json = payload_to_json(&value).unwrap();
        let text = std::str::from_utf8(&json).unwrap();
        // Struct order is v then fields; the fields array keeps input order.
        assert!(text.starts_with("{\"v\":1,\"fields\":["));
        let username = text.find("alice").unwrap();
        let password = text.find("s3cret").unwrap();
        let url = text.find("https://example.test").unwrap();
        assert!(username < password && password < url, "{text}");
        // Round trip keeps order and values.
        let parsed = parse_payload_json(&json).unwrap();
        assert_eq!(parsed, value);
        let keys: Vec<&str> = parsed
            .fields
            .iter()
            .map(|field| field.key.as_str())
            .collect();
        assert_eq!(keys, ["username", "password", "url"]);
    }

    #[test]
    fn field_key_regex_boundaries() {
        for key in [
            "a",
            "username",
            "a1",
            "a_b",
            "a-b",
            "a9_-z",
            &"a".repeat(64),
        ] {
            assert!(is_valid_field_key(key), "{key}");
            assert!(
                validate_payload(&payload(vec![(key, "x")])).is_ok(),
                "{key}"
            );
        }
        for key in [
            "",
            "A",
            "1user",
            "user name",
            "user.name",
            "user/name",
            "用户名",
            "user\u{0000}",
            &"a".repeat(65),
        ] {
            assert!(!is_valid_field_key(key), "{key:?}");
            let error = validate_payload(&payload(vec![(key, "x")])).unwrap_err();
            assert_invalid(error, "fields[0].key");
        }
    }

    #[test]
    fn duplicate_keys_are_invalid() {
        let duplicate = payload(vec![("user", "a"), ("password", "b"), ("user", "c")]);
        let error = validate_payload(&duplicate).unwrap_err();
        assert_invalid(error, "fields[2].key");
        // Case-distinct keys are distinct per the regex (lowercase only), so
        // only an exact duplicate is rejected.
        assert!(validate_payload(&payload(vec![("user", "a"), ("user2", "b")])).is_ok());
    }

    #[test]
    fn fields_must_be_non_empty_and_ordered_by_input() {
        let empty = SecretPayload::new(Vec::new());
        assert_invalid(validate_payload(&empty).unwrap_err(), "fields");
        // The payload cannot express "unordered"; the array order is preserved
        // (asserted in `valid_payload_preserves_field_order`).
        assert!(payload_to_json(&empty).is_err());
    }

    #[test]
    fn version_rules() {
        let mut v2 = payload(vec![("user", "x")]);
        v2.v = 2;
        let error = validate_payload(&v2).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
        let mut v0 = payload(vec![("user", "x")]);
        v0.v = 0;
        assert_invalid(validate_payload(&v0).unwrap_err(), "v");
    }

    #[test]
    fn field_value_limit_boundary() {
        let exact = payload(vec![("secret", &"x".repeat(SECRET_MAX_FIELD_VALUE_BYTES))]);
        assert!(validate_payload(&exact).is_ok());
        let over = payload(vec![(
            "secret",
            &"x".repeat(SECRET_MAX_FIELD_VALUE_BYTES + 1),
        )]);
        let error = validate_payload(&over).unwrap_err();
        assert_invalid(error, "fields[0].value");
        assert_eq!(
            validate_payload(&over).unwrap_err().reason(),
            Some("size_limit")
        );
    }

    /// Two fields sized so the serialized payload is exactly 16 KiB /
    /// 16 KiB + 1 byte; both per-field values stay under 8 KiB.
    fn payload_at_whole_limit(extra: usize) -> SecretPayload {
        let empty = payload(vec![("a", ""), ("b", "")]);
        let overhead = serde_json::to_vec(&empty).unwrap().len();
        let budget = SECRET_MAX_PAYLOAD_BYTES - overhead + extra;
        let a_len = budget / 2;
        let b_len = budget - a_len;
        assert!(a_len <= SECRET_MAX_FIELD_VALUE_BYTES);
        assert!(b_len <= SECRET_MAX_FIELD_VALUE_BYTES);
        SecretPayload::new(vec![
            SecretField::new("a", "x".repeat(a_len)),
            SecretField::new("b", "x".repeat(b_len)),
        ])
    }

    #[test]
    fn whole_payload_limit_boundary() {
        let exact = payload_at_whole_limit(0);
        assert_eq!(
            serde_json::to_vec(&exact).unwrap().len(),
            SECRET_MAX_PAYLOAD_BYTES
        );
        assert!(validate_payload(&exact).is_ok());

        let over = payload_at_whole_limit(1);
        assert_eq!(
            serde_json::to_vec(&over).unwrap().len(),
            SECRET_MAX_PAYLOAD_BYTES + 1
        );
        let error = validate_payload(&over).unwrap_err();
        assert_invalid(error, "payload");
        assert_eq!(
            validate_payload(&over).unwrap_err().reason(),
            Some("size_limit")
        );
    }

    #[test]
    fn malformed_and_non_utf8_json_are_integrity_failures() {
        for bytes in [
            b"not json".as_slice(),
            b"{\"v\":1}".as_slice(),
            b"{\"v\":1,\"fields\":\"nope\"}".as_slice(),
            b"{\"v\":1,\"fields\":[{\"key\":\"a\",\"value\":\"\xff\"}]}".as_slice(),
            // Truncated UTF-8 sequence inside a value.
            b"{\"v\":1,\"fields\":[{\"key\":\"a\",\"value\":\"\xe4\xb8\"}]}".as_slice(),
        ] {
            let error = parse_payload_json(bytes).unwrap_err();
            assert_eq!(error.code, ErrorCode::Io, "{bytes:?}");
            assert_eq!(error.reason(), Some("secret_integrity"));
        }
    }

    #[test]
    fn parsed_schema_violations_keep_their_codes() {
        // Authenticated-but-structurally-wrong payloads are E_INVALID /
        // E_UNSUPPORTED, not integrity errors (the bytes were decryptable).
        let empty = br#"{"v":1,"fields":[]}"#;
        assert_invalid(parse_payload_json(empty).unwrap_err(), "fields");
        let v2 = br#"{"v":2,"fields":[{"key":"a","value":"b"}]}"#;
        assert_eq!(
            parse_payload_json(v2).unwrap_err().code,
            ErrorCode::Unsupported
        );
    }

    /// Contract test: our pre-write verdict matches the landed vault
    /// validation for every boundary shape (codes must agree; context may be
    /// more precise here).
    #[test]
    fn verdicts_match_the_landed_vault_validation() {
        let big = SECRET_MAX_FIELD_VALUE_BYTES + 1;
        let key_64 = "a".repeat(64);
        let key_65 = "a".repeat(65);
        let big_value = "x".repeat(big);
        let mut v2 = payload(vec![("user", "x")]);
        v2.v = 2;
        let mut v0 = payload(vec![("user", "x")]);
        v0.v = 0;
        let cases = vec![
            payload(vec![("user", "x")]),
            SecretPayload::new(Vec::new()),
            payload(vec![("User", "x")]),
            payload(vec![("1user", "x")]),
            payload(vec![(key_64.as_str(), "x")]),
            payload(vec![(key_65.as_str(), "x")]),
            payload(vec![("user", "a"), ("user", "b")]),
            payload(vec![("big", big_value.as_str())]),
            v2,
            v0,
            payload_at_whole_limit(1),
        ];
        for (index, case) in cases.iter().enumerate() {
            let ours = validate_payload(case);
            let theirs = case.validate();
            assert_eq!(
                ours.is_ok(),
                theirs.is_ok(),
                "case {index} verdict mismatch: {ours:?} vs {theirs:?}"
            );
            if let (Err(ours), Err(theirs)) = (ours, theirs) {
                assert_eq!(ours.code, theirs.code, "case {index}");
            }
        }
    }
}
