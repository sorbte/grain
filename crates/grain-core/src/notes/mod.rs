//! Note representation: frontmatter parse/render, slug generation, path guard
//! and input limits (`docs/architecture.md` §5.2, §8.6).
//!
//! All write surfaces (MCP, CLI management writes, drift restore, later
//! sync/backup) must go through these functions so validation and normalization
//! cannot diverge.

mod frontmatter;

use std::collections::HashSet;

use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::constants::{
    MAX_BODY_BYTES, MAX_LIST_ITEMS, MAX_LIST_ITEM_CHARS, MAX_SLUG_BYTES, MAX_TITLE_CHARS,
};
use crate::error::{GrainError, Result};
use crate::types::{RenameInput, StoreInput, UpdateInput};

/// Frontmatter recognized by Grain. Unknown keys are preserved in `unknown`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Frontmatter {
    pub title: String,
    pub project: String,
    pub note_type: Option<String>,
    pub tags: Vec<String>,
    pub keywords: Vec<String>,
    pub created: String,
    pub updated: String,
    /// Unknown keys and values, kept in original order and written back.
    pub unknown: Vec<(String, Value)>,
}

/// Result of parsing a note file. Parsing is tolerant: malformed frontmatter
/// still yields the body plus warnings (`§5.2` read tolerance).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedNote {
    pub frontmatter: Option<Frontmatter>,
    pub body: String,
    pub warnings: Vec<String>,
}

/// Parse raw note bytes (tolerating BOM/CRLF/invalid UTF-8).
pub fn parse_note(bytes: &[u8]) -> ParsedNote {
    frontmatter::parse(bytes)
}

/// Serialize frontmatter + body with the fixed field order (`§5.2`).
pub fn render_note(frontmatter: &Frontmatter, body: &str) -> Vec<u8> {
    frontmatter::render(frontmatter, body)
}

/// Normalize body text: `\r\n`/`\r` become `\n`; everything else is preserved.
pub fn normalize_body(body: &str) -> String {
    if !body.contains('\r') {
        return body.to_string();
    }
    body.replace("\r\n", "\n").replace('\r', "\n")
}

/// Move-normalizing variant of [`normalize_body`] for owned write-path input.
///
/// Avoids copying a body that already uses `\n` (the documented/common case and
/// the 8 MiB large-body path) while applying exactly the same normalization.
pub fn normalize_body_owned(body: String) -> String {
    if !body.contains('\r') {
        return body;
    }
    body.replace("\r\n", "\n").replace('\r', "\n")
}

/// Validate title: non-empty after trim, <=200 characters, no control chars.
///
/// Titles are stored trimmed but otherwise verbatim (the path slug preserves
/// case; frontmatter normalization does not lowercase titles).
pub fn normalize_title(value: &str) -> Result<String> {
    let title = value.trim();
    if title.is_empty() {
        return Err(invalid("title", "title 不能为空"));
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(invalid(
            "title",
            format!("title 最多 {MAX_TITLE_CHARS} 个字符"),
        ));
    }
    if let Some(control) = title.chars().find(|ch| ch.is_control()) {
        return Err(invalid(
            "title",
            format!("title 不能包含控制字符 U+{:04X}", control as u32),
        ));
    }
    Ok(title.to_string())
}

/// Slugify a title: strip control characters/path separators/Windows reserved
/// names, truncate on a UTF-8 boundary to <=120 bytes.
///
/// The original case is preserved; path collision detection is a separate
/// concern (`collision_key`).
pub fn slugify(title: &str) -> String {
    let normalized: String = title.nfc().collect();
    let mut slug = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            continue;
        }
        slug.push(ch);
    }
    slug = slug.trim().to_string();
    slug = slug.trim_end_matches(['.', ' ']).to_string();
    if slug.is_empty() {
        return "untitled".to_string();
    }
    if slug.len() > MAX_SLUG_BYTES {
        slug = truncate_utf8(&slug, MAX_SLUG_BYTES);
    }
    slug = slug.trim_end_matches(['.', ' ']).to_string();
    if slug.is_empty() {
        return "untitled".to_string();
    }
    if is_windows_reserved_name(&slug) {
        slug.insert(0, '_');
    }
    slug
}

/// Truncate a string to at most `max_bytes` UTF-8 bytes on a character boundary.
fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = 0usize;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    text[..end].to_string()
}

/// Normalize a project: NFKC + lowercase, restricted whitelist (`§5.2`).
///
/// Allowed: Unicode letters/digits plus `-` and `_` (CJK is covered by
/// `char::is_alphanumeric`). `.`/`/`/`\`/`:` and control characters are rejected.
pub fn normalize_project(value: &str) -> Result<String> {
    let normalized: String = value.nfkc().collect::<String>().to_lowercase();
    if normalized.is_empty() {
        return Err(invalid("project", "project 不能为空"));
    }
    if let Some(illegal) = normalized
        .chars()
        .find(|ch| !(ch.is_alphanumeric() || matches!(ch, '-' | '_')))
    {
        return Err(invalid(
            "project",
            format!(
                "project 只允许字母、数字、-、_（含 CJK）；不允许字符 U+{:04X}",
                illegal as u32
            ),
        )
        .with_reason("project_whitelist"));
    }
    Ok(normalized)
}

/// Normalize tags: NFKC + lowercase, dedupe preserving order.
pub fn normalize_list(values: &[String]) -> Result<Vec<String>> {
    normalize_list_named(values, "tags")
}

/// Normalize keywords: trim, drop empty, dedupe preserving order.
///
/// Unlike `project`/`tags`, keywords are NOT NFKC+lowercased: the contract keeps
/// the original spelling/case for `kb_get` and `keywords_display` (`§5.6`);
/// retrieval lowercases them while preprocessing the index tokens instead.
pub fn normalize_keywords(values: &[String]) -> Result<Vec<String>> {
    let field = "keywords";
    if values.len() > MAX_LIST_ITEMS {
        return Err(invalid(
            field,
            format!("最多 {MAX_LIST_ITEMS} 项，实际 {}", values.len()),
        ));
    }
    let mut seen: HashSet<String> = HashSet::with_capacity(values.len());
    let mut normalized = Vec::with_capacity(values.len());
    for (index, value) in values.iter().enumerate() {
        let item = value.trim();
        if item.is_empty() {
            return Err(invalid(field, format!("第 {} 项不能为空", index + 1)));
        }
        if item.chars().count() > MAX_LIST_ITEM_CHARS {
            return Err(invalid(
                field,
                format!("第 {} 项最多 {MAX_LIST_ITEM_CHARS} 个字符", index + 1),
            ));
        }
        if seen.insert(item.to_string()) {
            normalized.push(item.to_string());
        }
    }
    Ok(normalized)
}

/// Normalize a named tags/keywords list, reporting `field` in error context.
pub fn normalize_list_named(values: &[String], field: &str) -> Result<Vec<String>> {
    if values.len() > MAX_LIST_ITEMS {
        return Err(invalid(
            field,
            format!("最多 {MAX_LIST_ITEMS} 项，实际 {}", values.len()),
        ));
    }
    let mut seen: HashSet<String> = HashSet::with_capacity(values.len());
    let mut normalized = Vec::with_capacity(values.len());
    for (index, value) in values.iter().enumerate() {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(invalid(field, format!("第 {} 项不能为空", index + 1)));
        }
        let item: String = trimmed.nfkc().collect::<String>().to_lowercase();
        let item = item.trim();
        if item.is_empty() {
            return Err(invalid(field, format!("第 {} 项不能为空", index + 1)));
        }
        if item.chars().count() > MAX_LIST_ITEM_CHARS {
            return Err(invalid(
                field,
                format!("第 {} 项最多 {MAX_LIST_ITEM_CHARS} 个字符", index + 1),
            ));
        }
        if seen.insert(item.to_string()) {
            normalized.push(item.to_string());
        }
    }
    Ok(normalized)
}

/// Validate a normalized date (`YYYY-M-D`/`YYYY/M/D`/ISO8601) -> `YYYY-MM-DD`.
///
/// Dates without an explicit offset are treated as UTC; values with an offset
/// are converted to the UTC calendar date.
pub fn normalize_date(value: &str) -> Result<String> {
    let text = value.trim();
    if text.is_empty() {
        return Err(invalid("date", "日期不能为空").with_reason("invalid_date"));
    }
    for format in ["%Y-%m-%d", "%Y/%m/%d"] {
        if let Ok(date) = chrono::NaiveDate::parse_from_str(text, format) {
            return Ok(date.format("%Y-%m-%d").to_string());
        }
    }
    if let Ok(datetime) = chrono::DateTime::parse_from_rfc3339(text) {
        return Ok(datetime
            .with_timezone(&chrono::Utc)
            .format("%Y-%m-%d")
            .to_string());
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%SZ",
        "%Y-%m-%d %H:%M:%SZ",
        "%Y%m%d",
    ] {
        if let Ok(datetime) = chrono::NaiveDateTime::parse_from_str(text, format) {
            return Ok(datetime.format("%Y-%m-%d").to_string());
        }
        if format == "%Y%m%d" {
            if let Ok(date) = chrono::NaiveDate::parse_from_str(text, format) {
                return Ok(date.format("%Y-%m-%d").to_string());
            }
        }
    }
    Err(invalid(
        "date",
        format!(
            "无法识别的日期格式：{}（支持 YYYY-M-D、YYYY/M/D、ISO 8601）",
            sanitize_for_message(text)
        ),
    )
    .with_reason("invalid_date"))
}

/// Short scalar `type` validation (optional).
pub fn normalize_note_type(value: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let text = raw.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.chars().count() > MAX_LIST_ITEM_CHARS {
        return Err(invalid(
            "type",
            format!("type 最多 {MAX_LIST_ITEM_CHARS} 个字符"),
        ));
    }
    if let Some(control) = text.chars().find(|ch| ch.is_control()) {
        return Err(invalid(
            "type",
            format!("type 不能包含控制字符 U+{:04X}", control as u32),
        ));
    }
    Ok(Some(text.to_string()))
}

/// Validate body bytes/characters: <=8 MiB and no control characters other than
/// `\n`, `\t` and `\r` (`\r` is normalized to `\n` by `normalize_body`).
pub fn validate_body(body: &str, field: &str) -> Result<()> {
    if body.len() > MAX_BODY_BYTES {
        return Err(invalid(
            field,
            format!("正文最多 {MAX_BODY_BYTES} 字节，实际 {} 字节", body.len()),
        ));
    }
    for (offset, ch) in body.char_indices() {
        if matches!(ch, '\n' | '\t' | '\r') {
            continue;
        }
        if ch.is_control() {
            return Err(invalid(
                field,
                format!(
                    "正文不能包含控制字符 U+{:04X}（字节偏移 {offset}）",
                    ch as u32
                ),
            ));
        }
    }
    Ok(())
}

/// Validate all `kb_store` input limits without producing side effects.
pub fn validate_store_input(input: &StoreInput) -> Result<()> {
    normalize_title(&input.title)?;
    normalize_project(&input.project)?;
    normalize_keywords(&input.keywords)?;
    if input.keywords.is_empty() {
        return Err(invalid("keywords", "keywords 至少需要 1 项"));
    }
    normalize_list_named(&input.tags, "tags")?;
    normalize_note_type(input.note_type.as_deref())?;
    validate_body(&input.body, "body")?;
    if let Some(created) = input.created.as_deref() {
        normalize_date(created).map_err(|error| retag_field(error, "created"))?;
    }
    Ok(())
}

/// Validate all `kb_update` input limits without producing side effects.
pub fn validate_update_input(input: &UpdateInput) -> Result<()> {
    validate_note_path(&input.path)?;
    if !input.has_changes() {
        return Err(invalid("changes", "kb_update 至少需要修改一个字段"));
    }
    if let Some(title) = input.title.as_deref() {
        normalize_title(title)?;
    }
    normalize_note_type(input.note_type.as_deref())?;
    if let Some(tags) = input.tags.as_deref() {
        normalize_list_named(tags, "tags")?;
    }
    if let Some(keywords) = input.keywords.as_deref() {
        normalize_keywords(keywords)?;
        if keywords.is_empty() {
            return Err(invalid("keywords", "keywords 至少需要 1 项"));
        }
    }
    if let Some(body) = input.body.as_deref() {
        validate_body(body, "body")?;
    }
    Ok(())
}

/// Validate all `kb_rename` input limits without producing side effects.
pub fn validate_rename_input(input: &RenameInput) -> Result<()> {
    validate_note_path(&input.path)?;
    if !input.has_changes() {
        return Err(invalid(
            "changes",
            "kb_rename 至少需要修改 title 或 project",
        ));
    }
    if let Some(title) = input.title.as_deref() {
        normalize_title(title)?;
    }
    if let Some(project) = input.project.as_deref() {
        normalize_project(project)?;
    }
    Ok(())
}

/// Validate a `notes/...` relative path (traversal, reserved names, ADS, ...).
///
/// The input is expected to be human-supplied: raw backslashes are rejected
/// (§8.6) and everything else is checked after `normalize_path`.
pub fn validate_note_path(relative: &str) -> Result<()> {
    if relative.contains('\\') {
        return Err(invalid("path", "路径不能包含反斜杠；请使用 /").with_reason("backslash"));
    }
    let normalized = normalize_path(relative)?;
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.first().copied() != Some(crate::constants::NOTES_DIR_NAME) {
        return Err(invalid("path", "笔记路径必须位于 notes/ 下").with_reason("outside_notes"));
    }
    if parts.len() < 3 {
        return Err(invalid(
            "path",
            "笔记路径必须形如 notes/<project>/<file>.md",
        ));
    }
    // Segment safety first so ADS/reserved/trailing issues get their own reason
    // instead of being reported as a generic extension mismatch.
    for segment in &parts[1..] {
        validate_path_segment(segment)?;
    }
    let file = *parts.last().expect("non-empty path");
    if file == ".md" || !file.ends_with(".md") {
        return Err(invalid("path", "笔记文件必须以 .md 结尾"));
    }
    Ok(())
}

/// Reject Windows-unsafe path segments (reserved names, trailing dot/space, ADS).
fn validate_path_segment(segment: &str) -> Result<()> {
    if segment.is_empty() {
        return Err(invalid("path", "路径不能包含空段"));
    }
    if let Some(control) = segment.chars().find(|ch| ch.is_control()) {
        return Err(invalid(
            "path",
            format!("路径不能包含控制字符 U+{:04X}", control as u32),
        ));
    }
    for ch in segment.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
            return Err(
                invalid("path", format!("路径段包含 Windows 不允许的字符 {ch:?}"))
                    .with_reason("invalid_path_char"),
            );
        }
    }
    if segment.ends_with('.') || segment.ends_with(' ') {
        return Err(
            invalid("path", "路径段不能以点或空格结尾").with_reason("trailing_dot_or_space")
        );
    }
    if is_windows_reserved_name(segment) {
        return Err(invalid("path", "路径段是 Windows 保留名").with_reason("reserved_name"));
    }
    Ok(())
}

/// True when `name` is a Windows reserved device name (optionally with
/// extension, e.g. `CON`/`con.md`/`LPT1.txt`).
pub fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    RESERVED
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

/// Build the canonical relative path for a project/title pair.
pub fn note_rel_path(project: &str, title: &str) -> String {
    format!(
        "{}/{}/{}.md",
        crate::constants::NOTES_DIR_NAME,
        project,
        slugify(title)
    )
}

/// Insert a deterministic `-N` suffix before the `.md` extension.
pub fn with_suffix(relative: &str, suffix: u32) -> String {
    match relative.strip_suffix(".md") {
        Some(stem) => format!("{stem}-{suffix}.md"),
        None => format!("{relative}-{suffix}"),
    }
}

/// Normalize a data-directory-relative path per §8.6 (NFC, `/`, no `./`).
///
/// Converts `\` to `/`, removes `.`/empty segments, applies NFC and rejects
/// absolute paths, `..`, NUL and control characters. Case is preserved.
pub fn normalize_path(relative: &str) -> Result<String> {
    if relative.is_empty() {
        return Err(invalid("path", "路径不能为空"));
    }
    if relative.contains('\0') {
        return Err(invalid("path", "路径不能包含 NUL").with_reason("path_nul"));
    }
    if let Some(control) = relative
        .chars()
        .find(|ch| ch.is_control() && *ch != '\u{0000}')
    {
        return Err(invalid(
            "path",
            format!("路径不能包含控制字符 U+{:04X}", control as u32),
        ));
    }
    let replaced = relative.replace('\\', "/");
    if replaced.starts_with('/') {
        return Err(invalid("path", "路径不能是绝对路径").with_reason("absolute_path"));
    }
    let bytes = replaced.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return Err(invalid("path", "路径不能包含盘符").with_reason("absolute_path"));
    }
    let normalized: String = replaced.nfc().collect();
    let mut segments: Vec<&str> = Vec::new();
    for segment in normalized.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return Err(invalid("path", "路径不能包含 ..").with_reason("path_traversal")),
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return Err(invalid("path", "路径不能为空"));
    }
    Ok(segments.join("/"))
}

/// Path collision key: NFC + Unicode casefold (Windows-insensitive semantics).
///
/// Used for every "would these two notes map to the same path?" decision so the
/// result is identical on Windows and Linux (§5.2).
pub fn collision_key(relative: &str) -> String {
    let replaced = relative.replace('\\', "/");
    let normalized: String = replaced.nfc().collect();
    fold_case(&normalized)
}

/// Unicode casefold approximation: lowercase plus the full-casefold
/// expansions that Rust's `to_lowercase` does not perform (ß, ligatures, ...).
pub fn fold_case(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{00DF}' | '\u{1E9E}' => folded.push_str("ss"), // ß / ẞ
            '\u{03C2}' => folded.push('\u{03C3}'),            // final sigma -> sigma
            '\u{FB00}' => folded.push_str("ff"),
            '\u{FB01}' => folded.push_str("fi"),
            '\u{FB02}' => folded.push_str("fl"),
            '\u{FB03}' => folded.push_str("ffi"),
            '\u{FB04}' => folded.push_str("ffl"),
            '\u{FB05}' | '\u{FB06}' => folded.push_str("st"),
            other => folded.extend(other.to_lowercase()),
        }
    }
    folded.nfc().collect()
}

/// Height of the note body in characters, used for summaries/logs (never body).
pub fn body_char_count(body: &str) -> usize {
    body.chars().count()
}

/// Convenience helper retained for early integration: error with a field ctx.
pub fn invalid(field: &str, message: impl Into<String>) -> GrainError {
    GrainError::invalid_field(field, message)
}

/// Replace the `field` in an existing error's context.
fn retag_field(mut error: GrainError, field: &str) -> GrainError {
    let data = error
        .data
        .get_or_insert_with(crate::error::ErrorData::default);
    let context = data
        .context
        .get_or_insert_with(crate::error::ErrorContext::default);
    context.field = Some(field.to_string());
    // Keep the error code; only the field attribution changes.
    let _ = &mut error;
    error
}

/// Keep user-visible messages short and free of control characters.
fn sanitize_for_message(text: &str) -> String {
    let mut out: String = text
        .chars()
        .take(64)
        .map(|ch| if ch.is_control() { '\u{FFFD}' } else { ch })
        .collect();
    if text.chars().count() > 64 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests;
