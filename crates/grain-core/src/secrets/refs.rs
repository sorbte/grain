//! Secret reference parsing for `secret_resolve` (`docs/architecture.md`
//! §6.6/§7.2, design D10, task 2.5).
//!
//! A ref is either `title` or `title#field`. Parsing splits on the **first**
//! `#`; the title must be non-empty (shared note-title rules: trimmed, ≤200
//! characters, no control characters) and the optional field must match the
//! payload field-key regex `^[a-z][a-z0-9_-]{0,63}$`. A call accepts 1–50 refs;
//! zero refs, a malformed ref, an invalid field name or more than 50 refs is
//! `E_INVALID` *before any data access* (design D11).
//!
//! Order and duplicates follow design D10: refs are returned in input order,
//! duplicates are **not** de-duplicated, and each ref is resolved and audited
//! independently. `[[secret:title#field]]` in note bodies is only a text
//! convention; it is not parsed or blocked by this module or the note path.

use crate::constants::{SECRET_REFS_MAX, SECRET_REFS_MIN};
use crate::error::{ErrorCode, GrainError, Result};

/// One parsed `secret_resolve` reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    /// Trimmed, NFC-normalized title (case preserved).
    pub title: String,
    /// Optional field key (`title#field`).
    pub field: Option<String>,
}

impl SecretRef {
    /// Parse one ref, attributing errors to `context.field = "refs"`.
    pub fn parse(text: &str) -> Result<Self> {
        parse_ref(text, "refs")
    }

    /// Reconstruct the normalized `title` / `title#field` text.
    pub fn as_text(&self) -> String {
        match &self.field {
            Some(field) => format!("{}#{field}", self.title),
            None => self.title.clone(),
        }
    }
}

/// Parse and validate a `secret_resolve` ref list (1–50 refs).
///
/// The count check runs first so an over-limit request is rejected without
/// inspecting (or later touching) any entry; per-ref errors carry
/// `context.field = refs[<index>]`.
pub fn parse_refs(refs: &[String]) -> Result<Vec<SecretRef>> {
    if refs.len() < SECRET_REFS_MIN || refs.len() > SECRET_REFS_MAX {
        return Err(invalid(
            "refs",
            format!(
                "secret_resolve 需要 {SECRET_REFS_MIN}–{SECRET_REFS_MAX} 个 ref，实际 {} 个",
                refs.len()
            ),
        ));
    }
    let mut parsed = Vec::with_capacity(refs.len());
    for (index, text) in refs.iter().enumerate() {
        parsed.push(parse_ref(text, &format!("refs[{index}]"))?);
    }
    Ok(parsed)
}

fn parse_ref(text: &str, field: &str) -> Result<SecretRef> {
    // Reject control characters anywhere before splitting; never echo the ref
    // text back (it may contain arbitrary user input).
    if let Some(control) = text.chars().find(|ch| ch.is_control()) {
        return Err(invalid(
            field,
            format!("ref 不能包含控制字符 U+{:04X}", control as u32),
        ));
    }
    let (title_part, field_part) = match text.split_once('#') {
        Some((title, field)) => (title, Some(field)),
        None => (text, None),
    };
    let title = crate::notes::normalize_title(title_part).map_err(|_| {
        invalid(
            field,
            "ref 的 title 必须非空、不超过 200 字符且不含控制字符",
        )
    })?;
    let title: String = {
        use unicode_normalization::UnicodeNormalization as _;
        title.nfc().collect()
    };
    let field = match field_part {
        Some("") => {
            return Err(invalid(field, "ref 的 field 不能为空（title# 非法）"));
        }
        Some(text) if !crate::secrets::payload::is_valid_field_key(text) => {
            return Err(invalid(
                field,
                "ref 的 field 必须匹配 ^[a-z][a-z0-9_-]{0,63}$",
            ));
        }
        Some(text) => Some(text.to_string()),
        None => None,
    };
    Ok(SecretRef { title, field })
}

fn invalid(field: &str, message: impl Into<String>) -> GrainError {
    GrainError::new(ErrorCode::Invalid, message).with_context(crate::error::ErrorContext {
        field: Some(field.to_string()),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn assert_ref_error(result: Result<Vec<SecretRef>>, field: &str) {
        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        assert_eq!(
            error.context().and_then(|context| context.field.as_deref()),
            Some(field)
        );
    }

    #[test]
    fn parses_title_and_title_field_refs() {
        let parsed = parse_refs(&refs(&["GitHub", "GitHub#password"])).unwrap();
        assert_eq!(
            parsed[0],
            SecretRef {
                title: "GitHub".to_string(),
                field: None
            }
        );
        assert_eq!(
            parsed[1],
            SecretRef {
                title: "GitHub".to_string(),
                field: Some("password".to_string())
            }
        );
        assert_eq!(parsed[1].as_text(), "GitHub#password");
        assert_eq!(parsed[0].as_text(), "GitHub");

        // Single-ref parsing is the same contract.
        let single = SecretRef::parse("GitHub#user-name_2").unwrap();
        assert_eq!(single.field.as_deref(), Some("user-name_2"));
        // 64-character field keys are the documented maximum.
        let key = format!("a{}", "b".repeat(63));
        assert!(SecretRef::parse(&format!("GitHub#{key}")).is_ok());
        // Titles are trimmed and NFC-normalized for matching.
        assert_eq!(
            SecretRef::parse("  Cafe\u{0301}  ").unwrap().title,
            "Caf\u{00e9}"
        );
    }

    #[test]
    fn splits_on_the_first_hash_only() {
        assert_ref_error(parse_refs(&refs(&["a#b#c"])), "refs[0]");
        assert_ref_error(parse_refs(&refs(&["#field"])), "refs[0]");
        assert_ref_error(parse_refs(&refs(&["title#"])), "refs[0]");
        assert_ref_error(parse_refs(&refs(&["title##"])), "refs[0]");
        assert_ref_error(parse_refs(&refs(&[""])), "refs[0]");
        assert_ref_error(parse_refs(&refs(&["   "])), "refs[0]");
    }

    #[test]
    fn invalid_field_names_are_rejected() {
        for bad in ["title#User", "title#1user", "title#user name", "title#用户"] {
            assert_ref_error(parse_refs(&refs(&[bad])), "refs[0]");
        }
    }

    #[test]
    fn control_characters_are_rejected() {
        for bad in ["Git\nHub", "Git\u{0000}Hub", "GitHub#pass\u{0001}word"] {
            assert_ref_error(parse_refs(&refs(&[bad])), "refs[0]");
        }
    }

    #[test]
    fn invalid_titles_are_rejected() {
        let too_long = format!(
            "{}#field",
            "x".repeat(crate::constants::MAX_TITLE_CHARS + 1)
        );
        assert_ref_error(parse_refs(&refs(&[&too_long])), "refs[0]");
    }

    #[test]
    fn ref_count_boundaries() {
        // Zero refs is E_INVALID (1–50 required).
        assert_ref_error(parse_refs(&[]), "refs");
        // 1 ref is fine.
        assert_eq!(parse_refs(&refs(&["one"])).unwrap().len(), 1);
        // Exactly 50 is fine; the order is preserved.
        let fifty: Vec<String> = (0..50).map(|index| format!("title{index}")).collect();
        let parsed = parse_refs(&fifty).unwrap();
        assert_eq!(parsed.len(), 50);
        assert_eq!(parsed[0].title, "title0");
        assert_eq!(parsed[49].title, "title49");
        // 51 is rejected before any per-ref work, even if all refs are valid.
        let fifty_one: Vec<String> = (0..51).map(|index| format!("title{index}")).collect();
        assert_ref_error(parse_refs(&fifty_one), "refs");
        assert_eq!(SECRET_REFS_MIN, 1);
        assert_eq!(SECRET_REFS_MAX, 50);
    }

    #[test]
    fn order_and_duplicates_are_preserved() {
        let parsed = parse_refs(&refs(&["b#password", "a", "b#password", "c#username"])).unwrap();
        assert_eq!(
            parsed
                .iter()
                .map(SecretRef::as_text)
                .collect::<Vec<String>>(),
            ["b#password", "a", "b#password", "c#username"]
        );
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0], parsed[2]);
    }

    #[test]
    fn error_value_is_the_offending_index() {
        let values = refs(&["ok", "also-ok", "bad#User"]);
        assert_ref_error(parse_refs(&values), "refs[2]");
    }

    #[test]
    fn errors_never_echo_ref_text() {
        let error = parse_refs(&refs(&["secret-title#BAD FIELD"])).unwrap_err();
        assert!(!error.message.contains("secret-title"));
        assert!(!error.message.to_lowercase().contains("bad field"));
    }
}
