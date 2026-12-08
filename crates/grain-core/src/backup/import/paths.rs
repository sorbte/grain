//! Package-path validation: the cross-platform rejection matrix for backup
//! import (`docs/architecture.md` §6.8/§8.1; design D2 step 4).
//!
//! Paths in a backup package come from another machine, so they are untrusted
//! input. The same checks run on Windows and Linux — the decision must not
//! depend on the host filesystem:
//!
//! - only `notes/**/*.md` and `secrets/**` (including `secrets/.vault/**`) are
//!   content; anything else is rejected;
//! - forward slashes only (a backslash is rejected, never normalized), no
//!   absolute path / drive letter / NUL / control character;
//! - no `.`/`..` segments, no empty segments, no trailing separator;
//! - paths must already be NFC (the exporter always writes NFC paths) and two
//!   paths that collide after NFC + Unicode casefold are rejected — that is the
//!   same collision rule as note paths (`§5.2`), so a package that would map two
//!   entries onto one Windows path never reaches extraction;
//! - names that Windows cannot represent (`<>:"|?*`, trailing dot/space,
//!   reserved device names) are rejected on both platforms instead of failing
//!   halfway through extraction on one of them;
//! - symbolic-link entries are rejected before extraction (`is_symlink`), see
//!   the package reader.

use unicode_normalization::UnicodeNormalization;

use crate::notes;
use crate::types::Domain;

use super::path_escape;

/// What one verified content path means for the import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ContentPath {
    /// `notes/**/*.md`: authority row with `domain=notes`.
    Notes,
    /// `secrets/*.md`: authority row with `domain=secrets`.
    Secret,
    /// `secrets/.vault/**`: ciphertext vault metadata; no authority row.
    Vault,
}

impl ContentPath {
    /// Authority domain for this classification (`None` for `.vault` files).
    pub(super) fn domain(self) -> Option<Domain> {
        match self {
            ContentPath::Notes => Some(Domain::Notes),
            ContentPath::Secret => Some(Domain::Secrets),
            ContentPath::Vault => None,
        }
    }
}

/// Validate one package content path and classify it.
pub(super) fn classify(path: &str) -> crate::error::Result<ContentPath> {
    validate_common(path)?;
    let segments: Vec<&str> = path.split('/').collect();
    match segments.first().copied() {
        Some("notes") => {
            if segments.len() < 2 || !path.ends_with(".md") {
                return Err(path_escape(format!(
                    "包内条目不在 notes/**/*.md 白名单：{path}"
                )));
            }
            Ok(ContentPath::Notes)
        }
        Some("secrets") => {
            let vault = segments.get(1).copied() == Some(".vault");
            if vault {
                if segments.len() < 3 {
                    return Err(path_escape(format!(
                        "包内条目不在 secrets/.vault/** 白名单：{path}"
                    )));
                }
                return Ok(ContentPath::Vault);
            }
            if segments.len() != 2 || !path.ends_with(".md") {
                return Err(path_escape(format!(
                    "包内条目不在 secrets/*.md 白名单：{path}"
                )));
            }
            Ok(ContentPath::Secret)
        }
        _ => Err(path_escape(format!(
            "包内条目不在 notes/** 或 secrets/** 白名单：{path}"
        ))),
    }
}

/// Host-independent safety checks shared by every content path.
fn validate_common(path: &str) -> crate::error::Result<()> {
    if path.is_empty() {
        return Err(path_escape("包内条目路径为空"));
    }
    if path.contains('\0') {
        return Err(path_escape(format!("包内条目路径包含 NUL：{path}")));
    }
    if path.contains('\\') {
        return Err(path_escape(format!(
            "包内条目路径包含反斜杠（包内必须使用 /）：{path}"
        )));
    }
    if path.starts_with('/') {
        return Err(path_escape(format!("包内条目是绝对路径：{path}")));
    }
    if let Some(control) = path.chars().find(|ch| ch.is_control()) {
        return Err(path_escape(format!(
            "包内条目路径包含控制字符 U+{:04X}：{path}",
            control as u32
        )));
    }
    let normalized: String = path.nfc().collect();
    if normalized != path {
        return Err(path_escape(format!(
            "包内条目路径不是 NFC 形式：{path}（拒绝非规范化路径，避免跨平台重名）"
        )));
    }
    if path.ends_with('/') {
        return Err(path_escape(format!("包内条目是目录路径：{path}")));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." {
            return Err(path_escape(format!("包内条目路径含空段或 . 段：{path}")));
        }
        if segment == ".." {
            return Err(path_escape(format!("包内条目路径含 .. 段：{path}")));
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(path_escape(format!(
                "包内条目路径段以点或空格结尾（Windows 无法表示）：{path}"
            )));
        }
        if let Some(invalid) = segment
            .chars()
            .find(|ch| matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            return Err(path_escape(format!(
                "包内条目路径含 Windows 非法字符 {invalid:?}：{path}"
            )));
        }
        let stem = segment.split('.').next().unwrap_or(segment);
        if is_windows_device_name(stem) {
            return Err(path_escape(format!(
                "包内条目路径使用 Windows 保留设备名：{path}"
            )));
        }
    }
    Ok(())
}

/// Windows reserved device names (case-insensitive); `CON.md` is reserved too.
fn is_windows_device_name(stem: &str) -> bool {
    const NAMES: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let upper = stem.to_ascii_uppercase();
    NAMES.iter().any(|name| *name == upper)
}

/// Collision key for "would these two package paths map to one entry?"
/// (`§5.2`: NFC + Unicode casefold, identical on Windows and Linux).
pub(super) fn collision_key(path: &str) -> String {
    notes::collision_key(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelist_classifies_the_three_content_scopes() {
        assert_eq!(
            classify("notes/a.md").unwrap(),
            ContentPath::Notes,
            "nested notes are allowed"
        );
        assert_eq!(classify("notes/grain/a.md").unwrap(), ContentPath::Notes);
        assert_eq!(classify("secrets/a.md").unwrap(), ContentPath::Secret);
        assert_eq!(
            classify("secrets/.vault/meta.json").unwrap(),
            ContentPath::Vault
        );
        assert_eq!(
            classify("secrets/.vault/wraps/abc.json").unwrap(),
            ContentPath::Vault
        );
    }

    #[test]
    fn whitelist_rejects_everything_else() {
        for path in [
            "",
            "notes",
            "notes/",
            "notes/a.txt",
            "authority.json",
            "manifest.json",
            "secrets",
            "secrets/",
            "secrets/.vault",
            "secrets/.vault/",
            "secrets/nested/a.md",
            "secrets/a.txt",
            "other/a.md",
            "/notes/a.md",
            "notes/../evil.md",
            "notes/./a.md",
            "notes//a.md",
            "notes\\a.md",
            "notes/a.md/",
        ] {
            let error = classify(path).unwrap_err();
            assert_eq!(
                error.reason(),
                Some("path_escape"),
                "must be rejected as path_escape: {path:?}"
            );
        }
    }

    #[test]
    fn host_independent_rejections_are_reported() {
        let cases = [
            ("notes/a\u{0}b.md", "NUL"),
            ("notes/a\u{7f}b.md", "控制字符"),
            ("notes/a:b.md", "非法字符"),
            ("notes/a?.md", "非法字符"),
            ("notes/a.", "点或空格结尾"),
            ("notes/a ", "点或空格结尾"),
            ("notes/CON.md", "设备名"),
            ("notes/con.md", "设备名"),
            ("notes/aux/x.md", "设备名"),
        ];
        for (path, needle) in cases {
            let error = classify(path).unwrap_err();
            assert_eq!(error.reason(), Some("path_escape"), "{path:?}");
            assert!(
                error.message.contains(needle),
                "message for {path:?} should mention {needle}: {error}"
            );
        }
    }

    #[test]
    fn non_nfc_and_case_variants_share_the_collision_rule() {
        let nfd = "notes/cafe\u{301}.md";
        assert_eq!(classify(nfd).unwrap_err().reason(), Some("path_escape"));
        // NFC vs NFD and ASCII case variants: same casefolded key.
        assert_eq!(collision_key("notes/A.md"), collision_key("notes/a.md"));
        assert_eq!(collision_key("notes/caf\u{e9}.md"), collision_key(nfd));
    }

    #[test]
    fn valid_paths_keep_distinct_collision_keys() {
        assert_ne!(collision_key("notes/a.md"), collision_key("notes/b.md"));
        assert_ne!(collision_key("notes/a.md"), collision_key("secrets/a.md"));
    }
}
