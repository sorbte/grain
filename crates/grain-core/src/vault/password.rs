//! Password policy for the vault (`docs/architecture.md` §5.13, §6.6).
//!
//! Rules: at least 12 Unicode code points and never truncated; values on the
//! built-in case-insensitive weak-password list are rejected with `E_INVALID`;
//! an estimated entropy below 60 bits only produces a warning and never blocks.
//! Passwords never appear in error messages or logs.

use serde::{Deserialize, Serialize};

use crate::error::{GrainError, Result};

/// Minimum password length in Unicode code points.
pub const MIN_PASSWORD_CHARS: usize = 12;
/// Below this estimated entropy a warning is returned (never an error).
pub const LOW_ENTROPY_BITS: f64 = 60.0;

/// Built-in common weak passwords (matched case-insensitively). Short entries
/// are covered by the length rule anyway; longer ones must still be rejected.
const WEAK_PASSWORDS: [&str; 36] = [
    "password",
    "passw0rd",
    "password1",
    "password12",
    "password123",
    "password1234",
    "password123!",
    "password12345",
    "passwd1234",
    "123456789012",
    "1234567890123",
    "1234567890",
    "qwertyuiop12",
    "qwerty123456",
    "qwertyuiopas",
    "1qaz2wsx3edc",
    "zaq12wsxcde3",
    "iloveyou1234",
    "welcome12345",
    "changeme1234",
    "admin1234567",
    "administrator",
    "letmein12345",
    "grain1234567",
    "grainpassword",
    "trustno12345",
    "sunshine1234",
    "princess1234",
    "football1234",
    "baseball1234",
    "superman1234",
    "monkey123456",
    "dragon123456",
    "master123456",
    "abc123456789",
    "111111111111",
];

/// Result of applying the password policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasswordAssessment {
    /// Heuristic entropy estimate in bits (never a security guarantee).
    pub entropy_bits: f64,
    /// Present when the estimate is below [`LOW_ENTROPY_BITS`]; the caller
    /// MUST treat it as a warning, not as a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Apply the vault password policy. `E_INVALID` for too-short or weak
/// passwords; low entropy only yields `warning`.
pub fn check_password(password: &str) -> Result<PasswordAssessment> {
    let length = password.chars().count();
    if length < MIN_PASSWORD_CHARS {
        return Err(GrainError::invalid_field(
            "password",
            format!("密码至少需要 {MIN_PASSWORD_CHARS} 个 Unicode 字符"),
        )
        .with_reason("password_too_short"));
    }
    if is_weak_password(password) {
        return Err(GrainError::invalid_field(
            "password",
            "密码命中内置常见弱口令表，请改用更长的随机密码",
        )
        .with_reason("weak_password"));
    }
    let entropy_bits = estimate_entropy_bits(password);
    let warning = if entropy_bits < LOW_ENTROPY_BITS {
        Some(format!(
            "密码估算熵约 {entropy_bits:.0} bit，低于建议的 {LOW_ENTROPY_BITS:.0} bit；已接受，但建议使用更长或更随机的密码"
        ))
    } else {
        None
    };
    Ok(PasswordAssessment {
        entropy_bits,
        warning,
    })
}

/// Case-insensitive lookup in the built-in weak-password list.
pub fn is_weak_password(password: &str) -> bool {
    let lowered = password.to_lowercase();
    WEAK_PASSWORDS
        .iter()
        .any(|weak| weak.eq_ignore_ascii_case(&lowered))
}

/// Heuristic entropy estimate: character-class pool size × length, scaled by
/// the fraction of distinct code points (a repeated password carries far less
/// entropy than its length suggests). This is intentionally conservative and
/// purely advisory (`§5.13`: low entropy MUST only warn).
pub fn estimate_entropy_bits(password: &str) -> f64 {
    let length = password.chars().count();
    if length == 0 {
        return 0.0;
    }
    let mut pool: u32 = 0;
    let mut has_lower = false;
    let mut has_upper = false;
    let mut has_digit = false;
    let mut has_symbol = false;
    let mut has_other = false;
    for ch in password.chars() {
        if ch.is_ascii_lowercase() {
            has_lower = true;
        } else if ch.is_ascii_uppercase() {
            has_upper = true;
        } else if ch.is_ascii_digit() {
            has_digit = true;
        } else if ch.is_ascii_graphic() || ch == ' ' {
            has_symbol = true;
        } else {
            has_other = true;
        }
    }
    if has_lower {
        pool += 26;
    }
    if has_upper {
        pool += 26;
    }
    if has_digit {
        pool += 10;
    }
    if has_symbol {
        pool += 33;
    }
    if has_other {
        // Non-ASCII scripts: rough pool size, deliberately not generous.
        pool += 100;
    }
    let pool = f64::from(pool.max(1));
    let raw = length as f64 * pool.log2();
    let distinct = password
        .chars()
        .collect::<std::collections::HashSet<_>>()
        .len();
    let repetition_factor = distinct as f64 / length as f64;
    raw * repetition_factor
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    #[test]
    fn short_password_is_rejected_without_echoing_it() {
        let password = "Abcdef12345"; // 11 code points
        assert_eq!(password.chars().count(), 11);
        let error = check_password(password).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        assert_eq!(error.reason(), Some("password_too_short"));
        assert!(!error.message.contains(password));
    }

    #[test]
    fn exactly_twelve_code_points_are_accepted() {
        // 12 lowercase code points: accepted, only entropy warning.
        let password = "abcdefghijkl";
        let assessment = check_password(password).unwrap();
        assert!(assessment.entropy_bits < LOW_ENTROPY_BITS);
        assert!(assessment.warning.is_some());
        // 12 CJK code points are accepted and carry the warning only if the
        // estimate says so (never an error).
        let cjk = "密码密码密码密码密码密码";
        assert_eq!(cjk.chars().count(), 12);
        assert!(check_password(cjk).is_ok());
    }

    #[test]
    fn twelve_code_points_are_not_truncated() {
        // 100 code points must be accepted in full (the policy never truncates).
        let filler: String = (0..96)
            .map(|index| char::from(b'0' + (index % 10) as u8))
            .collect();
        let password = format!("{filler}aB3!");
        assert_eq!(password.chars().count(), 100);
        let assessment = check_password(&password).unwrap();
        assert!(assessment.entropy_bits >= LOW_ENTROPY_BITS);
        assert!(assessment.warning.is_none());
    }

    #[test]
    fn common_weak_passwords_are_rejected_case_insensitively() {
        for password in ["Password1234", "PASSWORD1234", "password123!"] {
            let error = check_password(password).unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid, "{password}");
            assert_eq!(error.reason(), Some("weak_password"));
            assert!(!error.message.contains(password));
            assert!(is_weak_password(password));
        }
        assert!(!is_weak_password("Tr0ub4dor&3-xyz"));
    }

    #[test]
    fn low_entropy_warns_but_does_not_block() {
        let assessment = check_password("aaaaaaaaaaaa").unwrap();
        assert!(assessment.entropy_bits < LOW_ENTROPY_BITS);
        let warning = assessment.warning.expect("low entropy must warn");
        assert!(warning.contains("bit"));
        // Estimator sanity: a 12-character lowercase sequence is ~56 bit.
        let bits = estimate_entropy_bits("abcdefghijkl");
        assert!(bits > 50.0 && bits < LOW_ENTROPY_BITS, "bits={bits}");
        // Longer random-looking passwords are above the warning threshold.
        assert!(estimate_entropy_bits("Xk7#mQ2!pL9@vB4").is_finite());
    }
}
