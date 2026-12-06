//! `secrets/<slug>.md` entry shell: plaintext frontmatter + exactly one
//! `grain-secret` ciphertext block (`docs/architecture.md` §5.3, task 2.1).
//!
//! On-disk shape:
//!
//! ````markdown
//! ---
//! title: GitHub 生产账号
//! created: 2026-12-04
//! updated: 2026-12-04
//! ---
//!
//! ```grain-secret
//! v: 1
//! vault: <vaultId>
//! nonce: <base64 12 B>
//! data: <base64 ciphertext>
//! tag: <base64 16 B>
//! ```
//! ````
//!
//! Only `title`/`created`/`updated` and the relative path are plaintext; every
//! field key/value lives inside the encrypted payload. Parsing is strict:
//!
//! * missing/duplicated/unclosed blocks, unknown plaintext frontmatter fields,
//!   extra plaintext outside the block, invalid base64 or wrong nonce/tag
//!   lengths are `E_IO` with `context.reason = secret_integrity` and never
//!   yield partial plaintext;
//! * a block version above v1 is `E_UNSUPPORTED`.
//!
//! The YAML/base64 block codec (`EncodedSecretBlock`) is landed `p1-vault-core`
//! code and is reused as-is; this module only adds the outer Markdown shell,
//! the uniqueness/shape checks and the error mapping. It performs in-memory
//! work only — the authoritative object read path belongs to the engine.

use crate::error::{ErrorCode, GrainError, Result};
use crate::notes::{normalize_date, normalize_title, parse_note};
use crate::vault::crypto::{EncodedSecretBlock, SecretBlock};

pub use crate::constants::{SECRET_BLOCK_FENCE, SECRET_FRONTMATTER_FIELDS};

/// A parsed entry shell: plaintext metadata plus the still-encrypted block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretShell {
    /// Plaintext frontmatter `title` (trimmed, NFC-normalized).
    pub title: String,
    /// Plaintext frontmatter `created` (`YYYY-MM-DD`).
    pub created: String,
    /// Plaintext frontmatter `updated` (`YYYY-MM-DD`).
    pub updated: String,
    /// The decrypted-block metadata/ciphertext (never plaintext).
    pub block: SecretBlock,
}

/// Frontmatter serialization order is fixed: `title`, `created`, `updated`.
#[derive(serde::Serialize)]
struct ShellFrontmatter<'a> {
    title: &'a str,
    created: &'a str,
    updated: &'a str,
}

impl SecretShell {
    /// Build a shell for a write, validating the plaintext metadata and block.
    ///
    /// Input violations are `E_INVALID` with `context.field`
    /// (`title`/`created`/`updated`/`v`); a block version above v1 is
    /// `E_UNSUPPORTED`. Dates are normalized to `YYYY-MM-DD` and the title is
    /// trimmed, matching the write-path contract.
    pub fn new(
        title: impl Into<String>,
        created: impl Into<String>,
        updated: impl Into<String>,
        block: SecretBlock,
    ) -> Result<Self> {
        let title = normalize_title(&title.into())?;
        let created =
            normalize_date(&created.into()).map_err(|error| with_field(error, "created"))?;
        let updated =
            normalize_date(&updated.into()).map_err(|error| with_field(error, "updated"))?;
        block.validate_metadata()?;
        Ok(Self {
            title,
            created,
            updated,
            block,
        })
    }

    /// Parse an entry file's bytes (read path).
    ///
    /// The bytes are the authoritative object content, so strictness matters:
    /// any structural damage is `E_IO`/`secret_integrity` and no plaintext or
    /// partial shell is returned. A future block version is `E_UNSUPPORTED`
    /// (checked before decoding the remaining lines so it keeps working when a
    /// future version changes them).
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        // The shell is UTF-8 Markdown; reject non-UTF-8 instead of silently
        // lossy-decoding a damaged object.
        if std::str::from_utf8(bytes).is_err() {
            return Err(crate::secrets::secret_integrity(
                "密码条目文件不是合法 UTF-8",
            ));
        }
        let parsed = parse_note(bytes);
        let frontmatter = parsed
            .frontmatter
            .ok_or_else(|| crate::secrets::secret_integrity("密码条目缺少 frontmatter"))?;
        // Only the three documented metadata fields may be plaintext; any other
        // field (including note-only keys) is outside the format and rejected.
        if !frontmatter.unknown.is_empty() {
            return Err(crate::secrets::secret_integrity(
                "密码条目 frontmatter 包含允许范围外的明文字段",
            ));
        }
        let title = normalize_title(&frontmatter.title)
            .map_err(|_| crate::secrets::secret_integrity("密码条目 title 非法"))?;
        let created = normalize_date(&frontmatter.created)
            .map_err(|_| crate::secrets::secret_integrity("密码条目 created 非法"))?;
        let updated = normalize_date(&frontmatter.updated)
            .map_err(|_| crate::secrets::secret_integrity("密码条目 updated 非法"))?;

        let block_body = extract_single_block_body(&parsed.body)?;
        let block = decode_block(&block_body)?;
        Ok(Self {
            title,
            created,
            updated,
            block,
        })
    }

    /// Serialize the entry file bytes (LF, UTF-8, canonical field order).
    ///
    /// The metadata is re-validated because the struct fields are public; the
    /// output always contains exactly one `grain-secret` fence and never any
    /// field value in plaintext.
    pub fn render(&self) -> Result<Vec<u8>> {
        let title = normalize_title(&self.title)?;
        let created =
            normalize_date(&self.created).map_err(|error| with_field(error, "created"))?;
        let updated =
            normalize_date(&self.updated).map_err(|error| with_field(error, "updated"))?;
        self.block.validate_metadata()?;
        let frontmatter = ShellFrontmatter {
            title: &title,
            created: &created,
            updated: &updated,
        };
        let yaml = serde_yaml::to_string(&frontmatter).map_err(|error| {
            GrainError::io_reason(
                "secret_shell",
                format!("密码条目 frontmatter 序列化失败：{error}"),
            )
        })?;
        let mut out = String::with_capacity(yaml.len() + 256);
        out.push_str("---\n");
        out.push_str(&yaml);
        out.push_str("---\n\n");
        out.push_str(&EncodedSecretBlock::from_block(&self.block).to_markdown_block());
        Ok(out.into_bytes())
    }

    /// Plaintext metadata as returned by `secret_list` (§5.3: no unlock needed).
    pub fn metadata(&self) -> (&str, &str, &str) {
        (&self.title, &self.created, &self.updated)
    }

    /// Consume the shell and return the encrypted block.
    pub fn into_block(self) -> SecretBlock {
        self.block
    }
}

/// Extract the body of the single `grain-secret` fence from the Markdown body
/// (after frontmatter).
///
/// Exactly one block is required; duplicate fences, an unclosed block, a stray
/// closing fence or any non-whitespace content outside the block are integrity
/// failures (only frontmatter and the block may carry file content).
fn extract_single_block_body(body: &str) -> Result<String> {
    let open_fence = format!("```{SECRET_BLOCK_FENCE}");
    let mut inside = false;
    let mut blocks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut outside = String::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if !inside {
            if trimmed == open_fence {
                inside = true;
                current.clear();
            } else if trimmed == "```" {
                return Err(crate::secrets::secret_integrity(
                    "密码条目密文块围栏不匹配（多余的结束围栏）",
                ));
            } else {
                outside.push_str(line);
                outside.push('\n');
            }
            continue;
        }
        if trimmed == "```" {
            blocks.push(std::mem::take(&mut current));
            inside = false;
            continue;
        }
        current.push_str(line);
        current.push('\n');
    }
    if inside {
        return Err(crate::secrets::secret_integrity("密码条目密文块未闭合"));
    }
    if !outside.trim().is_empty() {
        return Err(crate::secrets::secret_integrity(
            "密码条目密文块之外存在额外明文内容",
        ));
    }
    if blocks.len() != 1 {
        return Err(crate::secrets::secret_integrity(format!(
            "密码条目必须恰好包含 1 个 grain-secret 密文块，实际 {} 个",
            blocks.len()
        )));
    }
    Ok(blocks.remove(0))
}

/// Decode the YAML block body into a validated [`SecretBlock`].
fn decode_block(body: &str) -> Result<SecretBlock> {
    // Version pre-check: a future version is `E_UNSUPPORTED` even if it changes
    // the other block lines, per §5.3 ("块 v != 1 -> E_UNSUPPORTED").
    let value: serde_yaml::Value = serde_yaml::from_str(body)
        .map_err(|_| crate::secrets::secret_integrity("密码条目密文块不是合法 YAML"))?;
    let mapping = value
        .as_mapping()
        .ok_or_else(|| crate::secrets::secret_integrity("密码条目密文块不是 YAML 映射"))?;
    let version = mapping
        .get("v")
        .and_then(serde_yaml::Value::as_u64)
        .ok_or_else(|| crate::secrets::secret_integrity("密码条目密文块缺少或非法版本 v"))?;
    if version > u64::from(crate::constants::SECRET_FORMAT_VERSION) {
        return Err(GrainError::unsupported(format!(
            "密码条目密文块版本 {version} 不受支持"
        )));
    }
    if version != u64::from(crate::constants::SECRET_FORMAT_VERSION) {
        return Err(crate::secrets::secret_integrity(format!(
            "密码条目密文块版本 {version} 非法"
        )));
    }
    let encoded: EncodedSecretBlock = serde_yaml::from_str(body)
        .map_err(|_| crate::secrets::secret_integrity("密码条目密文块缺少必填行或格式损坏"))?;
    // Invalid base64 / nonce/tag length / bad vault id are integrity failures on
    // read (the bytes were stored by a writer that must have produced v1).
    let block = encoded.to_block().map_err(map_block_error)?;
    block.validate_metadata().map_err(map_block_error)?;
    Ok(block)
}

/// Keep `E_UNSUPPORTED`; map every other block-decode failure to
/// `E_IO`/`secret_integrity` (§5.3, task 2.1).
fn map_block_error(error: GrainError) -> GrainError {
    if error.code == ErrorCode::Unsupported {
        error
    } else {
        crate::secrets::secret_integrity(
            "密码条目密文块损坏（缺少必填行、base64 非法或 nonce/tag 长度错误）",
        )
    }
}

/// Re-attribute an error to a frontmatter field without changing its code.
fn with_field(mut error: GrainError, field: &str) -> GrainError {
    let data = error
        .data
        .get_or_insert_with(crate::error::ErrorData::default);
    let context = data
        .context
        .get_or_insert_with(crate::error::ErrorContext::default);
    context.field = Some(field.to_string());
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::{MAX_TITLE_CHARS, SECRET_NONCE_BYTES, SECRET_TAG_BYTES};
    use crate::error::ErrorCode;
    use crate::vault::crypto::{seal_entry, SecretField, SecretPayload, KEY_BYTES};

    const PATH: &str = "secrets/github.md";
    const SENTINEL: &str = "s3cret-sentinel-value";

    fn vault_id() -> String {
        "ab".repeat(16)
    }

    fn payload() -> SecretPayload {
        SecretPayload::new(vec![
            SecretField::new("username", "alice"),
            SecretField::new("password", SENTINEL),
        ])
    }

    fn block() -> SecretBlock {
        seal_entry(&[7u8; KEY_BYTES], &vault_id(), PATH, &payload()).unwrap()
    }

    fn sample_shell() -> SecretShell {
        SecretShell::new("GitHub 生产账号", "2026-12-04", "2026-12-05", block()).unwrap()
    }

    fn valid_text() -> String {
        let bytes = sample_shell().render().unwrap();
        String::from_utf8(bytes).unwrap()
    }

    fn assert_integrity(result: Result<SecretShell>, name: &str) {
        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode::Io, "{name}: {error:?}");
        assert_eq!(error.reason(), Some("secret_integrity"), "{name}");
        assert!(!error.message.contains(SENTINEL), "{name}");
    }

    #[test]
    fn round_trip_is_canonical_and_contains_no_plaintext_field_values() {
        let original = sample_shell();
        let bytes = original.render().unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.starts_with("---\n"));
        assert_eq!(text.matches("```grain-secret").count(), 1);
        assert!(text.contains("title: GitHub 生产账号"));
        // Field values never appear outside the encrypted block (§5.3).
        assert!(!text.contains("alice"));
        assert!(!text.contains(SENTINEL));
        // Fixed frontmatter order title -> created -> updated.
        let title_at = text.find("title:").unwrap();
        let created_at = text.find("created:").unwrap();
        let updated_at = text.find("updated:").unwrap();
        assert!(title_at < created_at && created_at < updated_at);
        // Exactly the five documented block lines (v/vault/nonce/data/tag).
        for line in ["v: 1", "vault: ", "nonce: ", "data: ", "tag: "] {
            assert!(text.contains(line), "missing {line}");
        }

        let parsed = SecretShell::parse(&bytes).unwrap();
        assert_eq!(parsed, original);
        assert_eq!(
            parsed.metadata(),
            ("GitHub 生产账号", "2026-12-04", "2026-12-05")
        );
        assert_eq!(parsed.block, original.block);
        // Re-rendering a parsed shell is byte-identical (stable format).
        assert_eq!(parsed.render().unwrap(), bytes);
    }

    #[test]
    fn parser_tolerates_bom_and_crlf() {
        let original = sample_shell();
        let text = String::from_utf8(original.render().unwrap()).unwrap();
        let crlf = text.replace('\n', "\r\n");
        for variant in [format!("\u{feff}{crlf}"), crlf.clone()] {
            let parsed = SecretShell::parse(variant.as_bytes()).unwrap();
            assert_eq!(parsed.title, "GitHub 生产账号");
            assert_eq!(parsed.block, original.block);
        }
    }

    #[test]
    fn metadata_is_normalized_on_write() {
        let shell =
            SecretShell::new("  GitHub  ", "2026/12/4", "2026-12-05T10:00:00Z", block()).unwrap();
        assert_eq!(shell.title, "GitHub");
        assert_eq!(shell.created, "2026-12-04");
        assert_eq!(shell.updated, "2026-12-05");
        // Round-tripped through render/parse stays canonical.
        let parsed = SecretShell::parse(&shell.render().unwrap()).unwrap();
        assert_eq!(parsed.metadata(), ("GitHub", "2026-12-04", "2026-12-05"));
    }

    #[test]
    fn write_path_rejects_invalid_metadata() {
        let cases: [(&str, &str, &str, &str); 4] = [
            ("", "2026-12-04", "2026-12-04", "title"),
            ("Bad\nTitle", "2026-12-04", "2026-12-04", "title"),
            ("GitHub", "not-a-date", "2026-12-04", "created"),
            ("GitHub", "2026-12-04", "2026-13-99", "updated"),
        ];
        for (title, created, updated, field) in cases {
            let error = SecretShell::new(title, created, updated, block()).unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid, "{title:?}");
            assert_eq!(
                error.context().and_then(|context| context.field.as_deref()),
                Some(field),
                "{title:?}"
            );
        }
        let long_title = "x".repeat(MAX_TITLE_CHARS + 1);
        assert!(SecretShell::new(long_title, "2026-12-04", "2026-12-04", block()).is_err());
    }

    #[test]
    fn unsupported_block_version_is_unsupported() {
        // A v2 block on disk (v and required lines present) is E_UNSUPPORTED.
        let text = valid_text().replace("v: 1", "v: 2");
        let error = SecretShell::parse(text.as_bytes()).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert!(!error.message.contains(SENTINEL));

        // Render must also refuse to write a future block version.
        let mut v2 = block();
        v2.v = 2;
        let error = SecretShell::new("GitHub", "2026-12-04", "2026-12-04", v2).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
    }

    #[test]
    fn unknown_block_version_zero_is_integrity() {
        let text = valid_text().replace("v: 1", "v: 0");
        assert_integrity(SecretShell::parse(text.as_bytes()), "v0");
    }

    #[test]
    fn missing_frontmatter_or_required_fields_is_integrity() {
        let text = valid_text();
        let block_part = text.find("```grain-secret").unwrap();
        let block_markdown = &text[block_part..];
        assert_integrity(
            SecretShell::parse(block_markdown.as_bytes()),
            "no frontmatter",
        );

        // Drop each required frontmatter line in turn.
        for field in SECRET_FRONTMATTER_FIELDS {
            let stripped: String = text
                .lines()
                .filter(|line| !line.starts_with(&format!("{field}:")))
                .collect::<Vec<_>>()
                .join("\n");
            assert_integrity(SecretShell::parse(stripped.as_bytes()), field);
        }

        // Invalid frontmatter YAML (tolerant note parser yields no frontmatter).
        let broken = text.replacen("title: ", "title: [", 1);
        assert_integrity(SecretShell::parse(broken.as_bytes()), "invalid yaml");

        // Extra plaintext frontmatter field is outside the documented shape.
        let extra = text.replacen("---\n\n```", "note: plaintext-leak\n---\n\n```", 1);
        assert_integrity(SecretShell::parse(extra.as_bytes()), "extra frontmatter");
    }

    #[test]
    fn block_shape_damage_is_integrity() {
        let text = valid_text();
        assert_integrity(
            SecretShell::parse(b"not markdown at all".as_slice()),
            "junk",
        );

        // Missing block.
        let frontmatter_only = text[..text.find("```grain-secret").unwrap()].to_string();
        assert_integrity(SecretShell::parse(frontmatter_only.as_bytes()), "no block");

        // Duplicate block.
        let duplicated = format!("{text}{text}");
        assert_integrity(SecretShell::parse(duplicated.as_bytes()), "duplicate block");

        // Unclosed block.
        let unclosed = text.trim_end_matches("```\n").to_string();
        assert_integrity(SecretShell::parse(unclosed.as_bytes()), "unclosed block");

        // Extra plaintext after the block.
        let mut extra = text.clone();
        extra.push_str("leaked: plaintext\n");
        assert_integrity(SecretShell::parse(extra.as_bytes()), "outside content");

        // Missing required block lines.
        for field in ["vault", "nonce", "data", "tag"] {
            let stripped: String = text
                .lines()
                .filter(|line| !line.starts_with(&format!("{field}: ")))
                .collect::<Vec<_>>()
                .join("\n");
            assert_integrity(SecretShell::parse(stripped.as_bytes()), field);
        }

        // Missing version line is structurally damaged (integrity).
        let stripped: String = text
            .lines()
            .filter(|line| !line.starts_with("v: "))
            .collect::<Vec<_>>()
            .join("\n");
        assert_integrity(SecretShell::parse(stripped.as_bytes()), "v");
    }

    #[test]
    fn invalid_base64_and_wrong_nonce_tag_lengths_are_integrity() {
        let text = valid_text();
        let invalid_b64 = text.replace("nonce: ", "nonce: !!!not-base64!!!  # ");
        // Replace the whole nonce value, not only the prefix.
        let nonce_line_start = invalid_b64.find("nonce: ").unwrap();
        let nonce_line_end = invalid_b64[nonce_line_start..]
            .find('\n')
            .map(|offset| nonce_line_start + offset)
            .unwrap();
        let mut rebuilt = invalid_b64[..nonce_line_start].to_string();
        rebuilt.push_str("nonce: !!!not-base64!!!");
        rebuilt.push_str(&invalid_b64[nonce_line_end..]);
        assert_integrity(SecretShell::parse(rebuilt.as_bytes()), "base64");

        use base64::engine::general_purpose::STANDARD as B64;
        use base64::Engine as _;

        // Nonce decoded length != 12 B.
        let short_nonce = format!("nonce: {}", B64.encode([0u8; SECRET_NONCE_BYTES - 1]));
        let mutated = replace_block_line(&text, "nonce", &short_nonce);
        assert_integrity(SecretShell::parse(mutated.as_bytes()), "nonce length");

        // Tag decoded length != 16 B.
        let short_tag = format!("tag: {}", B64.encode([0u8; SECRET_TAG_BYTES - 1]));
        let mutated = replace_block_line(&text, "tag", &short_tag);
        assert_integrity(SecretShell::parse(mutated.as_bytes()), "tag length");

        // Vault id must be 32 hex characters.
        let mutated = replace_block_line(&text, "vault", "vault: not-hex");
        assert_integrity(SecretShell::parse(mutated.as_bytes()), "vault id");
    }

    #[test]
    fn non_utf8_entry_bytes_are_integrity() {
        let mut bytes = valid_text().into_bytes();
        bytes[0] = 0xff;
        assert_integrity(SecretShell::parse(&bytes), "non utf8");
    }

    #[test]
    fn render_revalidates_mutated_metadata() {
        let mut shell = sample_shell();
        shell.title = "Bad\u{0007}Title".to_string();
        let error = shell.render().unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid);
        assert_eq!(
            error.context().and_then(|context| context.field.as_deref()),
            Some("title")
        );

        let mut shell = sample_shell();
        shell.created = "someday".to_string();
        let error = shell.render().unwrap_err();
        assert_eq!(
            error.context().and_then(|context| context.field.as_deref()),
            Some("created")
        );

        let mut shell = sample_shell();
        shell.block.v = 2;
        assert_eq!(shell.render().unwrap_err().code, ErrorCode::Unsupported);
    }

    /// Replace the line starting with `<prefix>: ` inside the fenced block.
    fn replace_block_line(text: &str, prefix: &str, replacement: &str) -> String {
        let mut out: Vec<&str> = text.lines().collect();
        let needle = format!("{prefix}: ");
        for line in out.iter_mut() {
            if line.starts_with(&needle) {
                *line = replacement;
                break;
            }
        }
        out.join("\n")
    }
}
