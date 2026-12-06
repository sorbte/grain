//! Title → path mapping and slug collision handling (`docs/architecture.md`
//! §5.3, task 2.4).
//!
//! A secret entry is uniquely identified by its title. The file name is derived
//! with the *shared note slug function* (`notes::slugify`), and collision
//! detection uses the shared NFC + Unicode-casefold key (`notes::collision_key`)
//! so the same title set maps to the same paths on Windows and Linux:
//!
//! * the same title always maps to the same file and `secret_set` replaces it;
//! * a different title that produces the same (casefolded, NFC-normalized) slug
//!   gets a deterministic `-2`…`-999` suffix;
//! * exhausting the suffix range is `E_CONFLICT` and never overwrites an
//!   existing entry.
//!
//! The module is pure: it never touches the filesystem or the authority
//! database. The caller supplies the currently known `(title, path)` pairs and
//! decides how to read them (design D4: title lookup scans `domain=secrets`
//! rows and the plaintext frontmatter).

use std::collections::HashSet;
use std::fmt;

use unicode_normalization::UnicodeNormalization;

use crate::constants::{MAX_SLUG_SUFFIX, SECRETS_DIR_NAME};
use crate::error::{GrainError, Result};
use crate::notes::{collision_key, normalize_title, slugify, with_suffix};

/// One existing secret entry used for title/path collision resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingSecret {
    /// Plaintext frontmatter title.
    pub title: String,
    /// Data-directory-relative normalized path (`secrets/<slug>.md`).
    pub path: String,
}

impl ExistingSecret {
    pub fn new(title: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            path: path.into(),
        }
    }
}

/// What `secret_set` should do with the resolved path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAction {
    /// No entry has this title yet; create the file.
    Create,
    /// The same title already exists at this path; replace it.
    Replace,
}

impl PathAction {
    /// Wire value used by `secret_set.structuredContent.action`
    /// (`"created"` / `"replaced"`, §7.2).
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Create => "created",
            Self::Replace => "replaced",
        }
    }
}

impl fmt::Display for PathAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_wire())
    }
}

/// Result of [`resolve_secret_path`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSecretPath {
    pub path: String,
    pub action: PathAction,
}

/// Canonical title identity: trimmed, NFC, case preserved.
///
/// Case is *not* folded for title identity (`Foo` and `foo` are different
/// titles), but their paths still collide through [`collision_key`] and the
/// second one receives a `-N` suffix.
pub fn title_key(title: &str) -> Result<String> {
    let normalized = normalize_title(title)?;
    Ok(normalized.nfc().collect())
}

/// Deterministic entry path for a title: `secrets/<slug>.md`.
///
/// The generated path is checked against the shared entry-path guard, so it can
/// never contain a nested directory, a trailing dot/space, a Windows reserved
/// name or any other `secrets/*.md` violation.
pub fn path_for_title(title: &str) -> Result<String> {
    let normalized = normalize_title(title)?;
    let slug = slugify(&normalized);
    let path = format!("{SECRETS_DIR_NAME}/{slug}.md");
    crate::secrets::aad::normalize_entry_path(&path)?;
    Ok(path)
}

/// Resolve the path `secret_set` must write for `title`.
///
/// 1. an existing entry with the same title (trim + NFC, case preserved) is
///    replaced at its current path — the same title always maps to the same
///    file;
/// 2. otherwise the deterministic base path is used;
/// 3. on a path collision (NFC + casefold, so identical on both platforms) the
///    first free `-2`…`-999` suffix is chosen;
/// 4. exhaustion is `E_CONFLICT` rather than an overwrite.
pub fn resolve_secret_path(title: &str, existing: &[ExistingSecret]) -> Result<ResolvedSecretPath> {
    let key = title_key(title)?;

    if let Some(found) = existing
        .iter()
        .find(|entry| existing_title_key(&entry.title) == key)
    {
        // Normalize defensively: authority paths are already normalized.
        let path = crate::secrets::aad::normalize_entry_path(&found.path)?;
        return Ok(ResolvedSecretPath {
            path,
            action: PathAction::Replace,
        });
    }

    let base = path_for_title(title)?;
    let collisions: HashSet<String> = existing
        .iter()
        .map(|entry| collision_key(&entry.path))
        .collect();
    if !collisions.contains(&collision_key(&base)) {
        return Ok(ResolvedSecretPath {
            path: base,
            action: PathAction::Create,
        });
    }
    for suffix in 2..=MAX_SLUG_SUFFIX {
        let candidate = with_suffix(&base, suffix);
        if !collisions.contains(&collision_key(&candidate)) {
            return Ok(ResolvedSecretPath {
                path: candidate,
                action: PathAction::Create,
            });
        }
    }
    Err(GrainError::conflict(format!(
        "密码条目路径冲突：同名 slug 的 -2…-{MAX_SLUG_SUFFIX} 后缀已耗尽"
    )))
}

/// Title identity for an already-stored entry (tolerates corrupt metadata: an
/// invalid stored title simply never matches).
fn existing_title_key(title: &str) -> String {
    title.trim().nfc().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    fn existing(pairs: &[(&str, &str)]) -> Vec<ExistingSecret> {
        pairs
            .iter()
            .map(|(title, path)| ExistingSecret::new(*title, *path))
            .collect()
    }

    #[test]
    fn path_is_deterministic_and_title_normalized() {
        assert_eq!(
            path_for_title("GitHub").unwrap(),
            "secrets/GitHub.md",
            "original case is preserved"
        );
        assert_eq!(path_for_title("  GitHub  ").unwrap(), "secrets/GitHub.md");
        assert_eq!(
            path_for_title("GitHub").unwrap(),
            path_for_title("GitHub").unwrap()
        );
        // CJK/emoji/spaces inside the title are valid file-name content.
        let unicode = path_for_title("GitHub 生产账号 🚀").unwrap();
        assert_eq!(unicode, "secrets/GitHub 生产账号 🚀.md");
        crate::secrets::aad::normalize_entry_path(&unicode).unwrap();
        // An empty/blank/control title never maps to a path.
        for bad in ["", "   ", "Bad\u{0000}", "Bad\nTitle"] {
            let error = path_for_title(bad).unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid, "{bad:?}");
            assert_eq!(
                error.context().and_then(|context| context.field.as_deref()),
                Some("title"),
                "{bad:?}"
            );
        }
        assert_eq!(
            path_for_title(&"x".repeat(crate::constants::MAX_TITLE_CHARS + 1))
                .unwrap_err()
                .code,
            ErrorCode::Invalid
        );
    }

    #[test]
    fn same_title_maps_to_the_same_file_and_replaces() {
        let entries = existing(&[("GitHub", "secrets/GitHub.md")]);
        for spelling in ["GitHub", "  GitHub  "] {
            let resolved = resolve_secret_path(spelling, &entries).unwrap();
            assert_eq!(resolved.path, "secrets/GitHub.md", "{spelling:?}");
            assert_eq!(resolved.action, PathAction::Replace, "{spelling:?}");
        }
        // A new title creates a new file.
        let resolved = resolve_secret_path("GitLab", &entries).unwrap();
        assert_eq!(resolved.path, "secrets/GitLab.md");
        assert_eq!(resolved.action, PathAction::Create);
        assert_eq!(resolved.action.as_wire(), "created");
        assert_eq!(PathAction::Replace.as_wire(), "replaced");
    }

    #[test]
    fn different_titles_with_the_same_slug_get_deterministic_suffixes() {
        let mut entries = existing(&[("GitHub", "secrets/GitHub.md")]);
        // "GitHub." slugifies to the same base file but is a different title.
        let second = resolve_secret_path("GitHub.", &entries).unwrap();
        assert_eq!(second.path, "secrets/GitHub-2.md");
        assert_eq!(second.action, PathAction::Create);
        entries.push(ExistingSecret::new("GitHub.", second.path.clone()));

        let third = resolve_secret_path("GitHub...", &entries).unwrap();
        assert_eq!(third.path, "secrets/GitHub-3.md");
        entries.push(ExistingSecret::new("GitHub...", third.path.clone()));

        // Re-running the same title replaces its suffixed path, never a new one.
        let again = resolve_secret_path("GitHub.", &entries).unwrap();
        assert_eq!(again.path, "secrets/GitHub-2.md");
        assert_eq!(again.action, PathAction::Replace);
    }

    #[test]
    fn casefold_collisions_are_identical_on_both_platforms() {
        // The shared collision key folds case, so `Foo.md` and `foo.md` are the
        // same file for collision purposes even on a case-sensitive filesystem.
        assert_eq!(
            collision_key("secrets/Foo.md"),
            collision_key("secrets/foo.md")
        );
        let entries = existing(&[("Foo", "secrets/Foo.md")]);
        let resolved = resolve_secret_path("foo", &entries).unwrap();
        assert_eq!(resolved.path, "secrets/foo-2.md");
        assert_eq!(resolved.action, PathAction::Create);

        // A pure re-case of the *same* title is still a different title.
        let resolved = resolve_secret_path("FOO", &entries).unwrap();
        assert_eq!(resolved.path, "secrets/FOO-2.md");
    }

    #[test]
    fn nfc_and_nfd_titles_are_the_same_title_and_path() {
        let nfc_title = "Caf\u{00e9}";
        let nfd_title = "Cafe\u{0301}";
        assert_eq!(title_key(nfc_title).unwrap(), title_key(nfd_title).unwrap());
        assert_eq!(
            collision_key("secrets/Caf\u{00e9}.md"),
            collision_key("secrets/Cafe\u{0301}.md")
        );
        // Same title identity -> replace the same file even if the stored path
        // uses the other normalization.
        let entries = vec![ExistingSecret::new(
            "Cafe\u{0301}",
            "secrets/Caf\u{00e9}.md",
        )];
        let resolved = resolve_secret_path(nfc_title, &entries).unwrap();
        assert_eq!(resolved.path, "secrets/Caf\u{00e9}.md");
        assert_eq!(resolved.action, PathAction::Replace);
    }

    #[test]
    fn suffix_range_exhaustion_is_conflict() {
        let mut entries = vec![ExistingSecret::new("GitHub", "secrets/GitHub.md")];
        for suffix in 2..=crate::constants::MAX_SLUG_SUFFIX {
            entries.push(ExistingSecret::new(
                format!("Occupied {suffix}"),
                format!("secrets/GitHub-{suffix}.md"),
            ));
        }
        let error = resolve_secret_path("GitHub.", &entries).unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
        // No new-entry creation is reported for an exhausted range.
        assert!(error.message.contains("999"));
    }

    #[test]
    fn windows_reserved_names_are_escaped() {
        for (title, expected) in [
            ("CON", "secrets/_CON.md"),
            ("con", "secrets/_con.md"),
            ("NUL", "secrets/_NUL.md"),
            ("LPT1", "secrets/_LPT1.md"),
            ("COM9", "secrets/_COM9.md"),
        ] {
            let path = path_for_title(title).unwrap();
            assert_eq!(path, expected, "{title}");
            crate::secrets::aad::normalize_entry_path(&path).unwrap();
            assert!(!crate::notes::is_windows_reserved_name(
                path.rsplit('/').next().unwrap()
            ));
        }
        // Reserved name with an extension is still escaped and stays valid.
        let path = path_for_title("CON.md").unwrap();
        assert!(path.starts_with("secrets/_CON"), "{path}");
        crate::secrets::aad::normalize_entry_path(&path).unwrap();
    }

    #[test]
    fn trailing_dot_and_space_matrix_yields_valid_paths() {
        // Title trimming is part of title identity; the slug additionally trims
        // trailing dots/spaces so no generated path segment can end with one.
        let mut entries: Vec<ExistingSecret> = Vec::new();
        let mut paths: Vec<String> = Vec::new();
        for title in ["Foo", "Foo.", "Foo ", " Foo ", "Foo..."] {
            let resolved = resolve_secret_path(title, &entries).unwrap();
            crate::secrets::aad::normalize_entry_path(&resolved.path).unwrap();
            let file = resolved.path.rsplit('/').next().unwrap();
            assert!(
                !file.ends_with('.') && !file.ends_with(' '),
                "{title:?} -> {}",
                resolved.path
            );
            entries.push(ExistingSecret::new(title, resolved.path.clone()));
            paths.push(resolved.path);
        }
        assert_eq!(paths[0], "secrets/Foo.md");
        assert_eq!(paths[1], "secrets/Foo-2.md");
        // "Foo " and " Foo " normalize to the same title as "Foo" -> replace.
        assert_eq!(paths[2], "secrets/Foo.md");
        assert_eq!(paths[3], "secrets/Foo.md");
        assert_eq!(paths[4], "secrets/Foo-3.md");
        // A title made only of dots/spaces still produces a valid file.
        let dots = path_for_title("...").unwrap();
        assert_eq!(dots, "secrets/untitled.md");
        crate::secrets::aad::normalize_entry_path(&dots).unwrap();
    }
}
