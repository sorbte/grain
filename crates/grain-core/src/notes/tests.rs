//! Unit tests for the note representation/path guard (`§5.2`/§8.6).

use super::*;
use crate::types::{RenameInput, StoreInput, UpdateInput};

fn store_input(title: &str, project: &str) -> StoreInput {
    StoreInput {
        title: title.to_string(),
        project: project.to_string(),
        keywords: vec!["demo".to_string()],
        ..Default::default()
    }
}

#[test]
fn frontmatter_round_trip_preserves_unknown_keys() {
    let frontmatter = Frontmatter {
        title: "Demo".to_string(),
        project: "grain".to_string(),
        note_type: None,
        tags: vec![],
        keywords: vec!["demo".to_string()],
        created: "2026-12-04".to_string(),
        updated: "2026-12-04".to_string(),
        unknown: vec![
            ("owner".to_string(), Value::String("ai".to_string())),
            ("score".to_string(), Value::from(1)),
        ],
    };
    let bytes = render_note(&frontmatter, "body");
    let parsed = parse_note(&bytes);
    assert_eq!(parsed.frontmatter, Some(frontmatter));
    assert_eq!(parsed.body, "body");
}

#[test]
fn slugify_preserves_case_and_strips_unsafe_characters() {
    assert_eq!(slugify("GORM Connection Pool"), "GORM Connection Pool");
    assert_eq!(slugify("a/b\\c:d*e?f"), "abcdef");
    assert_eq!(slugify("  trailing...  "), "trailing");
    assert_eq!(slugify("控制\u{0007}字符"), "控制字符");
    assert_eq!(slugify(""), "untitled");
    assert_eq!(slugify("..."), "untitled");
}

#[test]
fn slugify_rejects_windows_reserved_names() {
    assert_eq!(slugify("CON"), "_CON");
    assert_eq!(slugify("con"), "_con");
    assert_eq!(slugify("LPT1"), "_LPT1");
    assert_eq!(slugify("console"), "console");
}

#[test]
fn slugify_truncates_to_120_utf8_bytes_on_char_boundary() {
    let title = "中".repeat(100); // 300 bytes
    let slug = slugify(&title);
    assert_eq!(slug.len(), 120);
    assert!(slug.chars().all(|ch| ch == '中'));
    // A 4-byte emoji must not be split.
    let title = format!("{}{}", "a".repeat(119), "😀");
    let slug = slugify(&title);
    assert!(slug.len() <= 120);
    assert_eq!(slug, "a".repeat(119));
}

#[test]
fn collision_key_ignores_case_and_nfc_form() {
    let composed = "notes/grain/Caf\u{00E9}.md";
    let decomposed = "notes/grain/Cafe\u{0301}.md";
    assert_eq!(collision_key(composed), collision_key(decomposed));
    assert_eq!(
        collision_key("notes/Grain/A.md"),
        collision_key("notes/grain/a.md")
    );
    assert_ne!(
        collision_key("notes/grain/a.md"),
        collision_key("notes/grain/b.md")
    );
    // Full casefold expansions.
    assert_eq!(
        collision_key("notes/p/Straße.md"),
        collision_key("notes/p/STRASSE.md")
    );
}

#[test]
fn project_normalization_is_nfkc_lowercase_and_whitelisted() {
    assert_eq!(normalize_project("Grain-2026_x").unwrap(), "grain-2026_x");
    assert_eq!(normalize_project("ＧＲＡＩＮ").unwrap(), "grain");
    assert_eq!(normalize_project("知识库").unwrap(), "知识库");
    for illegal in ["", " ", "a.b", "a/b", "a\\b", "a:b", "a\u{0001}b"] {
        let error = normalize_project(illegal).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Invalid, "{illegal:?}");
    }
}

#[test]
fn list_normalization_is_nfkc_lowercase_and_dedupes_in_order() {
    let normalized = normalize_list(&[
        "ＲＵＳＴ".to_string(),
        " rust ".to_string(),
        "Postgres".to_string(),
    ])
    .unwrap();
    assert_eq!(normalized, vec!["rust", "postgres"]);
    assert!(normalize_list(&[" ".to_string()]).is_err());
    assert!(normalize_list(&[String::new()]).is_err());
    assert!(normalize_list(&vec!["a".to_string(); MAX_LIST_ITEMS + 1]).is_err());
    let too_long = "é".repeat(MAX_LIST_ITEM_CHARS + 1);
    assert!(normalize_list(&[too_long]).is_err());
}

#[test]
fn keywords_keep_original_text_while_tags_are_lowercased() {
    // `§5.6`: only tags/project are NFKC+lowercased; keywords are stored as the
    // original text (trimmed, deduped, empties rejected).
    let keywords = normalize_keywords(&[
        "  MaxOpenConns ".to_string(),
        "Connection Pool Leak".to_string(),
        "MaxOpenConns".to_string(),
    ])
    .unwrap();
    assert_eq!(keywords, vec!["MaxOpenConns", "Connection Pool Leak"]);
    assert!(normalize_keywords(&[" ".to_string()]).is_err());
    assert!(normalize_keywords(&vec!["a".to_string(); MAX_LIST_ITEMS + 1]).is_err());
    let too_long = "é".repeat(MAX_LIST_ITEM_CHARS + 1);
    assert!(normalize_keywords(&[too_long]).is_err());
}

#[test]
fn dates_are_normalized_to_utc_calendar_day() {
    assert_eq!(normalize_date("2026-12-04").unwrap(), "2026-12-04");
    assert_eq!(normalize_date("2026-1-4").unwrap(), "2026-01-04");
    assert_eq!(normalize_date("2026/1/4").unwrap(), "2026-01-04");
    assert_eq!(
        normalize_date("2026-12-04T23:30:00Z").unwrap(),
        "2026-12-04"
    );
    assert_eq!(
        normalize_date("2026-12-05T01:30:00+08:00").unwrap(),
        "2026-12-04"
    );
    assert_eq!(normalize_date("20261204").unwrap(), "2026-12-04");
    assert!(normalize_date("not-a-date").is_err());
    assert!(normalize_date("2026-13-01").is_err());
}

#[test]
fn body_limits_and_control_characters_are_enforced() {
    validate_body("普通正文\n第二行\t制表\r\n", "body").unwrap();
    let error = validate_body("bad\u{0001}body", "body").unwrap_err();
    assert_eq!(error.code, crate::error::ErrorCode::Invalid);
    assert_eq!(
        error.context().and_then(|context| context.field.as_deref()),
        Some("body")
    );
    let too_big = "a".repeat(MAX_BODY_BYTES + 1);
    assert!(validate_body(&too_big, "body").is_err());
    let exactly_max = "a".repeat(MAX_BODY_BYTES);
    validate_body(&exactly_max, "body").unwrap();
}

#[test]
fn title_limits_and_control_characters_are_enforced() {
    assert_eq!(normalize_title("  Demo  ").unwrap(), "Demo");
    assert!(normalize_title("").is_err());
    assert!(normalize_title("   ").is_err());
    assert!(normalize_title(&"字".repeat(MAX_TITLE_CHARS)).is_ok());
    assert!(normalize_title(&"字".repeat(MAX_TITLE_CHARS + 1)).is_err());
    assert!(normalize_title("bad\nline").is_err());
}

#[test]
fn store_input_validation_covers_required_fields_and_limits() {
    validate_store_input(&store_input("Demo", "Grain")).unwrap();
    assert!(validate_store_input(&store_input("", "grain")).is_err());
    assert!(validate_store_input(&store_input("demo", "bad project")).is_err());

    let mut input = store_input("demo", "grain");
    input.keywords.clear();
    assert!(validate_store_input(&input).is_err());

    let mut input = store_input("demo", "grain");
    input.keywords = vec![String::new()];
    assert!(validate_store_input(&input).is_err());

    let mut input = store_input("demo", "grain");
    input.body = "a".repeat(MAX_BODY_BYTES + 1);
    let error = validate_store_input(&input).unwrap_err();
    assert_eq!(
        error.context().and_then(|context| context.field.as_deref()),
        Some("body")
    );

    let mut input = store_input("demo", "grain");
    input.created = Some("bogus".to_string());
    let error = validate_store_input(&input).unwrap_err();
    assert_eq!(
        error.context().and_then(|context| context.field.as_deref()),
        Some("created")
    );
}

#[test]
fn update_and_rename_validation_reject_empty_changes() {
    let update = UpdateInput {
        path: "notes/grain/demo.md".to_string(),
        ..Default::default()
    };
    assert!(validate_update_input(&update).is_err());

    let rename = RenameInput {
        path: "notes/grain/demo.md".to_string(),
        ..Default::default()
    };
    assert!(validate_rename_input(&rename).is_err());

    let rename = RenameInput {
        path: "../escape.md".to_string(),
        title: Some("New".to_string()),
        ..Default::default()
    };
    assert!(validate_rename_input(&rename).is_err());

    let mut update = UpdateInput {
        path: "notes/grain/demo.md".to_string(),
        title: Some("New".to_string()),
        ..Default::default()
    };
    update.keywords = Some(vec![]);
    assert!(validate_update_input(&update).is_err());
}

#[test]
fn note_path_matrix_accepts_safe_paths() {
    for path in [
        "notes/grain/demo.md",
        "notes/grain/GORM 连接池泄漏排查.md",
        "notes/grain/nested/demo.md",
        "notes/知识库/条目.md",
    ] {
        validate_note_path(path).unwrap_or_else(|error| panic!("{path}: {error}"));
    }
}

#[test]
fn note_path_matrix_rejects_unsafe_paths() {
    for path in [
        "/abs/notes/a.md",
        "notes/../escape.md",
        "notes\\grain\\a.md",
        "secrets/a.md",
        "notes/a.md",
        "notes/grain/a.txt",
        "notes/grain/a.md:stream",
        "notes/grain/CON.md",
        "notes/grain/LPT1.txt",
        "notes/grain./a.md",
        "notes/grain /a.md",
        "notes/grain/bad<name>.md",
        "notes/grain/a\u{0000}.md",
        "notes/grain/a\u{0007}.md",
        "notes/grain/.md",
    ] {
        assert!(
            validate_note_path(path).is_err(),
            "{path:?} must be rejected"
        );
    }

    assert_eq!(
        validate_note_path("notes/../escape.md")
            .unwrap_err()
            .reason(),
        Some("path_traversal")
    );
    assert_eq!(
        validate_note_path("notes\\grain\\a.md")
            .unwrap_err()
            .reason(),
        Some("backslash")
    );
    assert_eq!(
        validate_note_path("secrets/a.md").unwrap_err().reason(),
        Some("outside_notes")
    );
    assert_eq!(
        validate_note_path("notes/grain/CON.md")
            .unwrap_err()
            .reason(),
        Some("reserved_name")
    );
    assert_eq!(
        validate_note_path("notes/grain/a.md:stream")
            .unwrap_err()
            .reason(),
        Some("invalid_path_char")
    );
    assert_eq!(
        validate_note_path("notes/grain./a.md")
            .unwrap_err()
            .reason(),
        Some("trailing_dot_or_space")
    );
}

#[test]
fn normalize_path_handles_nfc_and_dot_segments() {
    assert_eq!(
        normalize_path("notes/grain/a.md").unwrap(),
        "notes/grain/a.md"
    );
    assert_eq!(
        normalize_path("./notes//grain/a.md").unwrap(),
        "notes/grain/a.md"
    );
    assert_eq!(
        normalize_path("notes\\grain\\a.md").unwrap(),
        "notes/grain/a.md"
    );
    assert_eq!(
        normalize_path("notes/grain/Cafe\u{0301}.md").unwrap(),
        "notes/grain/Caf\u{00E9}.md"
    );
    assert!(normalize_path("").is_err());
    assert!(normalize_path("/abs").is_err());
    assert!(normalize_path("C:\\abs").is_err());
    assert!(normalize_path("../x").is_err());
    assert!(normalize_path("a/\u{0}/b").is_err());
}

#[test]
fn note_rel_path_and_suffix_use_the_same_slug_rule() {
    assert_eq!(
        note_rel_path("grain", "GORM 连接池泄漏排查"),
        "notes/grain/GORM 连接池泄漏排查.md"
    );
    assert_eq!(
        with_suffix("notes/grain/demo.md", 2),
        "notes/grain/demo-2.md"
    );
    assert_eq!(
        with_suffix("notes/grain/demo.md", 999),
        "notes/grain/demo-999.md"
    );
}
