//! YAML frontmatter parsing and rendering (`docs/architecture.md` §5.2).
//!
//! Parsing is deliberately tolerant (BOM / CRLF / invalid UTF-8 / missing,
//! unclosed or syntactically invalid frontmatter still yield the body plus
//! warnings). Rendering is strict: fixed field order, flow arrays, LF only and
//! unknown keys appended after the known ones in their original relative order.

use serde_json::Value;

use super::{normalize_body, Frontmatter, ParsedNote};

/// Stable warning codes attached to tolerant parses. They are diagnostics, not
/// part of the external wire contract.
pub(super) mod warn {
    pub const INVALID_UTF8: &str = "encoding.invalid_utf8";
    pub const BOM: &str = "encoding.bom";
    pub const CRLF: &str = "encoding.crlf";
    pub const MISSING: &str = "frontmatter.missing";
    pub const UNCLOSED: &str = "frontmatter.unclosed";
    pub const INVALID_YAML: &str = "frontmatter.invalid_yaml";
    pub const NOT_MAPPING: &str = "frontmatter.not_mapping";
}

/// Parse raw note bytes into optional frontmatter plus body.
pub(super) fn parse(bytes: &[u8]) -> ParsedNote {
    let mut warnings: Vec<String> = Vec::new();

    let decoded: std::borrow::Cow<'_, str> = match std::str::from_utf8(bytes) {
        Ok(text) => std::borrow::Cow::Borrowed(text),
        Err(_) => {
            warnings.push(warn::INVALID_UTF8.to_string());
            std::borrow::Cow::Owned(String::from_utf8_lossy(bytes).into_owned())
        }
    };

    let decoded = match decoded.strip_prefix('\u{FEFF}') {
        Some(rest) => {
            warnings.push(warn::BOM.to_string());
            std::borrow::Cow::Borrowed(rest)
        }
        None => decoded,
    };

    let had_crlf = decoded.contains("\r\n") || decoded.contains('\r');
    let normalized = normalize_body(&decoded);
    if had_crlf {
        warnings.push(warn::CRLF.to_string());
    }

    match split_frontmatter(&normalized) {
        Split::Missing => {
            warnings.push(warn::MISSING.to_string());
            ParsedNote {
                frontmatter: None,
                body: normalized,
                warnings,
            }
        }
        Split::Unclosed => {
            warnings.push(warn::UNCLOSED.to_string());
            // Nothing can be classified as authoritative frontmatter: return the
            // whole document as body so a tolerant read loses no text.
            ParsedNote {
                frontmatter: None,
                body: normalized,
                warnings,
            }
        }
        Split::Block { yaml, body } => {
            let body = strip_separator_blank_line(body).to_string();
            if yaml.trim().is_empty() {
                return ParsedNote {
                    frontmatter: Some(frontmatter_from_mapping(
                        &serde_yaml::Mapping::new(),
                        &mut warnings,
                    )),
                    body,
                    warnings,
                };
            }
            match serde_yaml::from_str::<serde_yaml::Value>(yaml) {
                Ok(value) if value.is_null() => ParsedNote {
                    frontmatter: Some(frontmatter_from_mapping(
                        &serde_yaml::Mapping::new(),
                        &mut warnings,
                    )),
                    body,
                    warnings,
                },
                Ok(serde_yaml::Value::Mapping(mapping)) => ParsedNote {
                    frontmatter: Some(frontmatter_from_mapping(&mapping, &mut warnings)),
                    body,
                    warnings,
                },
                Ok(_) => {
                    warnings.push(warn::NOT_MAPPING.to_string());
                    ParsedNote {
                        frontmatter: None,
                        body,
                        warnings,
                    }
                }
                Err(_) => {
                    warnings.push(warn::INVALID_YAML.to_string());
                    ParsedNote {
                        frontmatter: None,
                        body,
                        warnings,
                    }
                }
            }
        }
    }
}

/// Result of locating the frontmatter block.
enum Split<'a> {
    Missing,
    Unclosed,
    Block { yaml: &'a str, body: &'a str },
}

/// The input must already have LF line endings and no BOM.
fn split_frontmatter(text: &str) -> Split<'_> {
    let (first, rest) = match text.find('\n') {
        Some(index) => (&text[..index], &text[index + 1..]),
        None => (text, ""),
    };
    if first.trim_end() != "---" {
        return Split::Missing;
    }
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        let trimmed = content.trim_end();
        if trimmed == "---" || trimmed == "..." {
            return Split::Block {
                yaml: &rest[..offset],
                body: &rest[offset + line.len()..],
            };
        }
        offset += line.len();
    }
    Split::Unclosed
}

/// Remove the single blank line that separates frontmatter from body.
fn strip_separator_blank_line(body: &str) -> &str {
    body.strip_prefix('\n').unwrap_or(body)
}

fn frontmatter_from_mapping(map: &serde_yaml::Mapping, warnings: &mut Vec<String>) -> Frontmatter {
    let mut frontmatter = Frontmatter::default();
    for (key, value) in map {
        let Some(name) = key.as_str() else {
            warnings.push("frontmatter.key_not_string".to_string());
            continue;
        };
        match name {
            "title" => {
                if let Some(text) = scalar_text(value) {
                    frontmatter.title = text;
                } else {
                    warnings.push("frontmatter.invalid:title".to_string());
                }
            }
            "project" => {
                if let Some(text) = scalar_text(value) {
                    frontmatter.project = text;
                } else {
                    warnings.push("frontmatter.invalid:project".to_string());
                }
            }
            "type" => match scalar_text(value) {
                Some(text) => frontmatter.note_type = Some(text),
                None => warnings.push("frontmatter.invalid:type".to_string()),
            },
            "tags" => match scalar_list(value) {
                Some(items) => frontmatter.tags = items,
                None => warnings.push("frontmatter.invalid:tags".to_string()),
            },
            "keywords" => match scalar_list(value) {
                Some(items) => frontmatter.keywords = items,
                None => warnings.push("frontmatter.invalid:keywords".to_string()),
            },
            "created" => {
                if let Some(text) = scalar_text(value) {
                    frontmatter.created = text;
                } else {
                    warnings.push("frontmatter.invalid:created".to_string());
                }
            }
            "updated" => {
                if let Some(text) = scalar_text(value) {
                    frontmatter.updated = text;
                } else {
                    warnings.push("frontmatter.invalid:updated".to_string());
                }
            }
            _ => frontmatter
                .unknown
                .push((name.to_string(), value_to_json(value))),
        }
    }
    if frontmatter.title.is_empty() {
        warnings.push("frontmatter.missing_field:title".to_string());
    }
    if frontmatter.project.is_empty() {
        warnings.push("frontmatter.missing_field:project".to_string());
    }
    if frontmatter.keywords.is_empty() {
        warnings.push("frontmatter.missing_field:keywords".to_string());
    }
    frontmatter
}

/// Accept a scalar as text (tolerating numbers/bools written by hand).
fn scalar_text(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(text) => Some(text.clone()),
        serde_yaml::Value::Number(number) => Some(number.to_string()),
        serde_yaml::Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn scalar_list(value: &serde_yaml::Value) -> Option<Vec<String>> {
    let sequence = value.as_sequence()?;
    let mut items = Vec::with_capacity(sequence.len());
    for item in sequence {
        items.push(scalar_text(item)?);
    }
    Some(items)
}

/// Convert one YAML value to the JSON value preserved for unknown keys.
fn value_to_json(value: &serde_yaml::Value) -> Value {
    match value {
        serde_yaml::Value::Null => Value::Null,
        serde_yaml::Value::Bool(flag) => Value::Bool(*flag),
        serde_yaml::Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Value::from(value)
            } else if let Some(value) = number.as_u64() {
                Value::from(value)
            } else {
                number
                    .as_f64()
                    .and_then(serde_json::Number::from_f64)
                    .map_or(Value::Null, Value::Number)
            }
        }
        serde_yaml::Value::String(text) => Value::String(text.clone()),
        serde_yaml::Value::Sequence(sequence) => {
            Value::Array(sequence.iter().map(value_to_json).collect())
        }
        serde_yaml::Value::Mapping(mapping) => {
            let mut object = serde_json::Map::new();
            for (key, value) in mapping {
                object.insert(key_to_json_text(key), value_to_json(value));
            }
            Value::Object(object)
        }
        serde_yaml::Value::Tagged(tagged) => value_to_json(&tagged.value),
    }
}

fn key_to_json_text(value: &serde_yaml::Value) -> String {
    match scalar_text(value) {
        Some(text) => text,
        None => serde_yaml::to_string(value)
            .map(|text| text.trim().to_string())
            .unwrap_or_default(),
    }
}

/// Serialize frontmatter + body in the canonical form.
pub(super) fn render(frontmatter: &Frontmatter, body: &str) -> Vec<u8> {
    let mut text = String::with_capacity(body.len() + 256);
    text.push_str("---\n");
    push_field(&mut text, "title", &frontmatter.title);
    push_field(&mut text, "project", &frontmatter.project);
    if let Some(note_type) = frontmatter.note_type.as_deref() {
        if !note_type.is_empty() {
            push_field(&mut text, "type", note_type);
        }
    }
    push_flow_list(&mut text, "tags", &frontmatter.tags);
    push_flow_list(&mut text, "keywords", &frontmatter.keywords);
    push_field(&mut text, "created", &frontmatter.created);
    push_field(&mut text, "updated", &frontmatter.updated);
    for (key, value) in &frontmatter.unknown {
        text.push_str(&render_key(key));
        text.push_str(": ");
        text.push_str(&render_json_value(value));
        text.push('\n');
    }
    text.push_str("---\n\n");
    text.push_str(&normalize_body(body));
    text.into_bytes()
}

fn push_field(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push_str(": ");
    out.push_str(&render_scalar(value));
    out.push('\n');
}

fn push_flow_list(out: &mut String, key: &str, values: &[String]) {
    out.push_str(key);
    out.push_str(": [");
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&render_scalar(value));
    }
    out.push_str("]\n");
}

fn render_key(key: &str) -> String {
    if is_plain_key(key) {
        key.to_string()
    } else {
        render_quoted(key)
    }
}

fn is_plain_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        && !key.starts_with('.')
}

fn render_json_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => render_scalar(text),
        Value::Array(items) => {
            let mut out = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&render_json_value(item));
            }
            out.push(']');
            out
        }
        Value::Object(object) => {
            let mut out = String::from("{");
            for (index, (key, item)) in object.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&render_key(key));
                out.push_str(": ");
                out.push_str(&render_json_value(item));
            }
            out.push('}');
            out
        }
    }
}

/// Render one YAML scalar, quoting when a plain scalar would change meaning.
fn render_scalar(value: &str) -> String {
    if is_plain_scalar(value) {
        value.to_string()
    } else {
        render_quoted(value)
    }
}

fn is_plain_scalar(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let first = value.chars().next().unwrap();
    let last = value.chars().last().unwrap();
    if first.is_whitespace() || last.is_whitespace() {
        return false;
    }
    for ch in value.chars() {
        if ch.is_control() {
            return false;
        }
        // Reserved indicators; `:`/`#` are only special in some positions but
        // quoting conservatively is always valid YAML.
        if matches!(
            ch,
            ':' | '#'
                | ','
                | '['
                | ']'
                | '{'
                | '}'
                | '&'
                | '*'
                | '!'
                | '|'
                | '>'
                | '\''
                | '"'
                | '%'
                | '@'
                | '`'
                | '\\'
        ) {
            return false;
        }
    }
    if matches!(first, '-' | '?' | ':') {
        return false;
    }
    let lowered = value.to_ascii_lowercase();
    if matches!(
        lowered.as_str(),
        "null" | "~" | "true" | "false" | "yes" | "no" | "on" | "off"
    ) {
        return false;
    }
    if value.parse::<i64>().is_ok() || value.parse::<f64>().is_ok() {
        return false;
    }
    true
}

fn render_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            ch if ch.is_control() => {
                let mut buffer = [0u16; 2];
                for unit in ch.encode_utf16(&mut buffer) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Frontmatter {
        Frontmatter {
            title: "GORM 连接池泄漏排查".to_string(),
            project: "grain".to_string(),
            note_type: Some("experience".to_string()),
            tags: vec!["gorm".to_string(), "postgres".to_string()],
            keywords: vec![
                "connection pool leak".to_string(),
                "MaxOpenConns".to_string(),
                "连接耗尽".to_string(),
            ],
            created: "2026-12-04".to_string(),
            updated: "2026-12-04".to_string(),
            unknown: vec![],
        }
    }

    #[test]
    fn render_then_parse_round_trips() {
        let frontmatter = sample();
        let bytes = render(&frontmatter, "正文 Markdown。\n");
        let parsed = parse(&bytes);
        assert_eq!(parsed.frontmatter, Some(frontmatter));
        assert_eq!(parsed.body, "正文 Markdown。\n");
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    }

    #[test]
    fn render_uses_fixed_field_order_and_flow_arrays() {
        let bytes = render(&sample(), "body");
        let text = String::from_utf8(bytes).unwrap();
        let expected = concat!(
            "---\n",
            "title: GORM 连接池泄漏排查\n",
            "project: grain\n",
            "type: experience\n",
            "tags: [gorm, postgres]\n",
            "keywords: [connection pool leak, MaxOpenConns, 连接耗尽]\n",
            "created: 2026-12-04\n",
            "updated: 2026-12-04\n",
            "---\n\n",
            "body"
        );
        assert_eq!(text, expected);
    }

    #[test]
    fn unknown_keys_are_preserved_in_order_after_known_fields() {
        let mut frontmatter = sample();
        frontmatter.unknown = vec![
            ("source".to_string(), Value::String("manual".to_string())),
            ("rating".to_string(), Value::from(5)),
            (
                "nested".to_string(),
                serde_json::json!({"b": true, "a": [1, 2]}),
            ),
        ];
        let bytes = render(&frontmatter, "body");
        let text = String::from_utf8(bytes.clone()).unwrap();
        let updated = text.find("updated:").unwrap();
        let source = text.find("source:").unwrap();
        let rating = text.find("rating:").unwrap();
        let nested = text.find("nested:").unwrap();
        assert!(updated < source && source < rating && rating < nested);

        let parsed = parse(&bytes);
        let parsed_frontmatter = parsed.frontmatter.unwrap();
        assert_eq!(parsed_frontmatter.unknown, frontmatter.unknown);
        assert_eq!(parsed.body, "body");
    }

    #[test]
    fn scalar_values_are_quoted_when_required() {
        let mut frontmatter = sample();
        frontmatter.title = "2026".to_string();
        frontmatter.tags = vec!["a, b".to_string(), "true".to_string(), "x: y".to_string()];
        let bytes = render(&frontmatter, "");
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("title: \"2026\""));
        assert!(text.contains("tags: [\"a, b\", \"true\", \"x: y\"]"));
        let parsed = parse(&bytes);
        let parsed_frontmatter = parsed.frontmatter.unwrap();
        assert_eq!(parsed_frontmatter.title, "2026");
        assert_eq!(parsed_frontmatter.tags, frontmatter.tags);
    }

    #[test]
    fn missing_frontmatter_returns_body_with_warning() {
        let parsed = parse(b"just a body\n");
        assert!(parsed.frontmatter.is_none());
        assert_eq!(parsed.body, "just a body\n");
        assert!(parsed.warnings.iter().any(|w| w == warn::MISSING));
    }

    #[test]
    fn unclosed_frontmatter_returns_whole_document_with_warning() {
        let parsed = parse(b"---\ntitle: x\nbody without close");
        assert!(parsed.frontmatter.is_none());
        assert!(parsed.body.contains("body without close"));
        assert!(parsed.warnings.iter().any(|w| w == warn::UNCLOSED));
    }

    #[test]
    fn invalid_yaml_returns_body_after_block_with_warning() {
        let parsed = parse(b"---\ntitle: [unclosed\n---\nbody\n");
        assert!(parsed.frontmatter.is_none());
        assert_eq!(parsed.body, "body\n");
        assert!(parsed.warnings.iter().any(|w| w == warn::INVALID_YAML));
    }

    #[test]
    fn missing_required_fields_are_reported_as_warnings() {
        let parsed = parse(b"---\ntitle: only\n---\nbody");
        let frontmatter = parsed.frontmatter.unwrap();
        assert_eq!(frontmatter.title, "only");
        assert!(parsed
            .warnings
            .iter()
            .any(|warning| warning == "frontmatter.missing_field:project"));
        assert!(parsed
            .warnings
            .iter()
            .any(|warning| warning == "frontmatter.missing_field:keywords"));
    }

    #[test]
    fn bom_and_crlf_are_tolerated() {
        let input =
            b"\xEF\xBB\xBF---\r\ntitle: T\r\nproject: p\r\nkeywords: [k]\r\n---\r\n\r\nbody\r\n";
        let parsed = parse(input);
        let frontmatter = parsed.frontmatter.unwrap();
        assert_eq!(frontmatter.title, "T");
        assert_eq!(frontmatter.project, "p");
        assert_eq!(frontmatter.keywords, vec!["k".to_string()]);
        assert_eq!(parsed.body, "body\n");
        assert!(parsed.warnings.iter().any(|w| w == warn::BOM));
        assert!(parsed.warnings.iter().any(|w| w == warn::CRLF));
    }

    #[test]
    fn invalid_utf8_is_replaced_with_warning() {
        let mut input = b"---\ntitle: ".to_vec();
        input.extend_from_slice(&[0xFF, 0xFE]);
        input.extend_from_slice(b"\nproject: p\nkeywords: [k]\n---\nbody");
        let parsed = parse(&input);
        assert!(parsed.warnings.iter().any(|w| w == warn::INVALID_UTF8));
        assert!(parsed.frontmatter.is_some());
        assert_eq!(parsed.body, "body");
    }

    #[test]
    fn empty_frontmatter_block_is_tolerated() {
        let parsed = parse(b"---\n---\nbody");
        let frontmatter = parsed.frontmatter.unwrap();
        assert!(frontmatter.title.is_empty());
        assert_eq!(parsed.body, "body");
    }

    #[test]
    fn extra_blank_lines_before_body_are_preserved_after_the_separator() {
        let parsed = parse(b"---\ntitle: t\n---\n\n\nbody");
        assert_eq!(parsed.body, "\nbody");
    }
}
