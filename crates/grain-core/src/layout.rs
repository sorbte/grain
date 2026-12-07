//! Data-directory resolution and layout (`docs/architecture.md` §4.6, §5.1).
//!
//! Resolution order: `--data-dir` > `GRAIN_HOME` > platform default
//! (`%USERPROFILE%\Grain` on Windows, `$HOME/Grain` on Linux).
//! `.grain/` is created on daemon start; `notes/`/`secrets/` are only created
//! by the first write (read-only commands must not create user skeleton).

use std::path::{Component, Path, PathBuf};

use crate::constants::*;
use crate::error::{GrainError, Result};
use crate::platform;

/// Resolved data directory plus the documented derived paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDir {
    root: PathBuf,
}

impl DataDir {
    /// Resolve from process environment.
    pub fn resolve(cli: Option<&Path>) -> Result<Self> {
        let grain_home = std::env::var("GRAIN_HOME").ok();
        let home = default_home();
        Self::resolve_with(cli, grain_home.as_deref(), home.as_deref())
    }

    /// Testable resolver that does not touch the process environment.
    pub fn resolve_with(
        cli: Option<&Path>,
        grain_home: Option<&str>,
        home: Option<&Path>,
    ) -> Result<Self> {
        let root = if let Some(cli_path) = cli {
            let path = if cli_path.is_absolute() {
                cli_path.to_path_buf()
            } else {
                std::env::current_dir()?.join(cli_path)
            };
            normalize_absolute(&path)?
        } else if let Some(value) = grain_home {
            let path = Path::new(value);
            if !path.is_absolute() {
                return Err(
                    GrainError::invalid("GRAIN_HOME 必须是绝对路径（当前值不是绝对路径）")
                        .with_reason("GRAIN_HOME_not_absolute"),
                );
            }
            normalize_absolute(path)?
        } else if let Some(home) = home {
            normalize_absolute(&home.join(DEFAULT_DATA_DIR_NAME_LINUX))?
        } else {
            return Err(GrainError::invalid(
                "无法确定默认数据目录：未找到用户主目录；请使用 --data-dir 或 GRAIN_HOME",
            )
            .with_reason("home_unavailable"));
        };

        reject_unsupported_filesystem(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn display(&self) -> String {
        self.root.display().to_string()
    }

    pub fn grain_dir(&self) -> PathBuf {
        self.root.join(GRAIN_DIR_NAME)
    }

    pub fn notes_dir(&self) -> PathBuf {
        self.root.join(NOTES_DIR_NAME)
    }

    pub fn secrets_dir(&self) -> PathBuf {
        self.root.join(SECRETS_DIR_NAME)
    }

    pub fn gitignore_path(&self) -> PathBuf {
        self.root.join(".gitignore")
    }

    pub fn daemon_lock_path(&self) -> PathBuf {
        self.grain_dir().join(DAEMON_LOCK_NAME)
    }

    pub fn daemon_json_path(&self) -> PathBuf {
        self.grain_dir().join(DAEMON_JSON_NAME)
    }

    /// Local IPC socket (Linux AF_UNIX; Windows currently falls back to
    /// loopback TCP because std has no stable AF_UNIX bind there).
    pub fn ipc_socket_path(&self) -> PathBuf {
        self.grain_dir().join("ipc.sock")
    }

    pub fn token_path(&self) -> PathBuf {
        self.grain_dir().join(TOKEN_FILE_NAME)
    }

    pub fn settings_path(&self) -> PathBuf {
        self.grain_dir().join(SETTINGS_FILE_NAME)
    }

    pub fn daemon_log_path(&self) -> PathBuf {
        self.grain_dir().join(DAEMON_LOG_NAME)
    }

    pub fn authority_dir(&self) -> PathBuf {
        self.grain_dir().join("authority")
    }

    pub fn authority_db_path(&self) -> PathBuf {
        self.authority_dir().join(AUTHORITY_DB_NAME)
    }

    pub fn objects_dir(&self) -> PathBuf {
        self.authority_dir().join(OBJECTS_DIR_NAME)
    }

    pub fn index_dir(&self) -> PathBuf {
        self.grain_dir().join("index")
    }

    pub fn index_current_path(&self) -> PathBuf {
        self.index_dir().join(INDEX_CURRENT_NAME)
    }

    pub fn index_generation_dir(&self, generation: u64) -> PathBuf {
        self.index_dir().join(format!("{generation:012}"))
    }

    pub fn drift_dir(&self) -> PathBuf {
        self.grain_dir().join(DRIFT_DIR_NAME)
    }

    pub fn shares_dir(&self) -> PathBuf {
        self.grain_dir().join("shares")
    }

    pub fn backup_dir(&self) -> PathBuf {
        self.grain_dir().join("backup-restore")
    }

    pub fn audit_path(&self) -> PathBuf {
        self.grain_dir().join("audit.jsonl")
    }

    pub fn sync_state_path(&self) -> PathBuf {
        self.grain_dir().join("sync-state.json")
    }

    pub fn known_hosts_path(&self) -> PathBuf {
        self.grain_dir().join("known_hosts")
    }

    /// Absolute path of a data-directory-relative note path (`notes/...`).
    pub fn absolute(&self, relative: &str) -> PathBuf {
        self.root
            .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
    }

    /// Create `.grain/` and its runtime subdirectories with restricted
    /// permissions. Must not create `notes/`/`secrets/` (§4.6).
    ///
    /// Existing directories are only *verified*, not re-ACLed: re-applying a
    /// DACL on every startup is both slow and was the source of the Windows
    /// inherit-only child ACE bug. Explicit repair is `doctor --fix-acl`.
    pub fn ensure_runtime(&self) -> Result<()> {
        // §4.6: `daemon start/ensure` creates `<data-dir>/.grain` on first run;
        // the data-directory root itself is created if the operator pointed
        // `--data-dir` at a path that does not exist yet. Only `.grain/` (never
        // `notes/`/`secrets/`) is initialized here.
        if !self.root.exists() {
            std::fs::create_dir_all(&self.root).map_err(|error| {
                GrainError::io_reason(
                    "data_dir_create",
                    format!("无法创建数据目录 {}：{error}", self.display()),
                )
            })?;
        }
        for dir in [
            self.grain_dir(),
            self.authority_dir(),
            self.objects_dir(),
            self.index_dir(),
            self.drift_dir(),
            self.shares_dir(),
            self.backup_dir(),
        ] {
            if dir.is_dir() {
                platform::verify_private(&dir, true)?;
            } else {
                platform::ensure_private_dir(&dir)?;
            }
        }
        Ok(())
    }

    /// Create the user skeleton. Only called by the first write path.
    ///
    /// `secrets/` is a sensitive directory (`§8.3`): it is created with private
    /// permissions (Linux `0700` / restricted Windows DACL) and verified, so a
    /// vault created later cannot inherit a world-readable directory.
    pub fn ensure_user_skeleton(&self) -> Result<()> {
        std::fs::create_dir_all(self.notes_dir())
            .map_err(|error| GrainError::io_reason("", format!("创建 notes/ 失败: {error}")))?;
        platform::ensure_private_dir(&self.secrets_dir())?;
        platform::verify_private(&self.secrets_dir(), true)?;
        self.ensure_gitignore()
    }

    /// Idempotently make the data-directory root `.gitignore` ignore `.grain/`
    /// (§5.1/D8).
    ///
    /// Existing content and line order are preserved; the entry is only
    /// appended when no equivalent line is present (`.grain/`, `.grain`,
    /// `/.grain/`, `/.grain`). Commented-out lines (`# .grain/`) do not count.
    /// The write goes through the atomic platform layer, so a crash cannot
    /// leave a half-written ignore file.
    pub fn ensure_gitignore(&self) -> Result<()> {
        let path = self.gitignore_path();
        let mut content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(GrainError::io_reason(
                    "gitignore_read",
                    format!("读取 .gitignore 失败 {}：{error}", path.display()),
                ))
            }
        };
        if gitignore_ignores_grain(&content) {
            return Ok(());
        }
        // Keep the user's final line intact: only add a separator when the file
        // does not already end with a newline.
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(GITIGNORE_GRAIN_ENTRY);
        content.push('\n');
        platform::atomic_write(&path, content.as_bytes())
    }

    /// True when the user skeleton exists (used by read-only commands to avoid
    /// creating it).
    pub fn has_user_skeleton(&self) -> bool {
        self.notes_dir().is_dir() && self.secrets_dir().is_dir()
    }

    /// Idempotently ensure the root `.gitattributes` contains exactly the
    /// documented `* text eol=lf` line (`§5.1`/`§6.7` `sync init`).
    ///
    /// The user's other lines and their order are preserved; the entry is only
    /// appended when no line already declares LF checkout. The write goes through
    /// the atomic platform layer so a crash cannot leave a half-written file.
    pub fn ensure_gitattributes(&self) -> Result<()> {
        let path = self.root.join(".gitattributes");
        let mut content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(GrainError::io_reason(
                    "gitattributes_read",
                    format!("读取 .gitattributes 失败 {}：{error}", path.display()),
                ))
            }
        };
        if gitattributes_forces_lf(&content) {
            return Ok(());
        }
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(GITATTRIBUTES_LF_ENTRY);
        content.push('\n');
        platform::atomic_write(&path, content.as_bytes())
    }
}

/// The `.gitignore` line that keeps the rebuildable/private `.grain/` metadata
/// out of git (§5.1).
const GITIGNORE_GRAIN_ENTRY: &str = ".grain/";

/// The documented `.gitattributes` line that keeps LF bytes on checkout (§6.7).
const GITATTRIBUTES_LF_ENTRY: &str = "* text eol=lf";

/// Whether `content` already forces LF checkout with the documented entry.
///
/// Accepts any line declaring `text` + `eol=lf` (e.g. `* text eol=lf` plus
/// extra attributes); comments and unrelated rules do not count.
fn gitattributes_forces_lf(content: &str) -> bool {
    content.lines().any(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return false;
        }
        let mut parts = line.split_whitespace();
        let Some(pattern) = parts.next() else {
            return false;
        };
        if pattern != "*" {
            return false;
        }
        let rest: Vec<&str> = parts.collect();
        rest.contains(&"text") && rest.contains(&"eol=lf")
    })
}

/// Whether `content` already contains a line equivalent to `.grain/`.
///
/// Accepts the documented equivalent spellings and ignores blank lines,
/// comments and unrelated patterns (e.g. `grain/` or `notes/.grain/`).
fn gitignore_ignores_grain(content: &str) -> bool {
    content.lines().any(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return false;
        }
        let line = line.strip_prefix('/').unwrap_or(line);
        line.trim_end_matches('/') == ".grain"
    })
}

fn default_home() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(unix)]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

/// Reject data directories on filesystems that cannot honour Grain's platform
/// contract. Linux drvfs (`/mnt/*`) is the documented forbidden location.
fn reject_unsupported_filesystem(#[allow(unused_variables)] path: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let text = path.to_string_lossy();
        if text == "/mnt" || text.starts_with("/mnt/") {
            return Err(GrainError::invalid(format!(
                "数据目录不能位于 /mnt/*（drvfs）：{}；请使用 ext4 路径",
                path.display()
            ))
            .with_reason("unsupported_filesystem"));
        }
    }
    Ok(())
}

/// Lexically normalize an absolute path: remove `.` components and resolve `..`.
/// No filesystem access, so it also works for paths that do not exist yet.
pub fn normalize_absolute(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(GrainError::invalid(format!(
            "路径必须是绝对路径：{}",
            path.display()
        )));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Path::new(std::path::MAIN_SEPARATOR_STR)),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err(GrainError::invalid(format!("路径越界：{}", path.display())));
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(GrainError::invalid("路径为空"));
    }
    Ok(out)
}

/// Resolve a data-directory-relative path, rejecting traversal and absolute
/// input. Returns the normalized relative path (forward slashes).
pub fn normalize_relative(relative: &str) -> Result<String> {
    if relative.is_empty() {
        return Err(GrainError::invalid("路径不能为空"));
    }
    if relative.contains('\0') {
        return Err(GrainError::invalid("路径不能包含 NUL").with_reason("path_nul"));
    }
    let replaced = relative.replace('\\', "/");
    if replaced.starts_with('/') {
        return Err(GrainError::invalid("路径不能是绝对路径").with_reason("absolute_path"));
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in replaced.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                return Err(GrainError::invalid("路径不能包含 ..").with_reason("path_traversal"))
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(GrainError::invalid("路径不能为空"));
    }
    Ok(parts.join("/"))
}

/// Derive the current UTC date as `YYYY-MM-DD`.
pub fn today_utc() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// Current UTC timestamp in RFC3339.
pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Current UTC timestamp suitable for a drift evidence directory name.
pub fn now_drift_stamp() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn cli_data_dir_wins_and_relative_path_resolves_against_cwd() {
        let dir = tempdir().unwrap();
        let resolved = DataDir::resolve_with(Some(dir.path()), Some("C:\\ignored"), None).unwrap();
        assert_eq!(resolved.root(), dir.path());

        let relative = Path::new("relative-data");
        let resolved = DataDir::resolve_with(Some(relative), None, None).unwrap();
        assert!(resolved.root().is_absolute());
        assert!(resolved.root().ends_with("relative-data"));
    }

    #[test]
    fn grain_home_must_be_absolute() {
        let error = DataDir::resolve_with(None, Some("relative/home"), None).unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::Invalid);
    }

    #[test]
    fn default_uses_home_directory() {
        let home = tempdir().unwrap();
        let resolved = DataDir::resolve_with(None, None, Some(home.path())).unwrap();
        assert_eq!(
            resolved.root(),
            &home.path().join(DEFAULT_DATA_DIR_NAME_LINUX)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_rejects_mnt_data_directory() {
        let error = DataDir::resolve_with(Some(Path::new("/mnt/e/grain")), None, None).unwrap_err();
        assert_eq!(error.reason(), Some("unsupported_filesystem"));
    }

    #[test]
    fn runtime_creation_does_not_create_user_skeleton() {
        let dir = tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        assert!(data.grain_dir().is_dir());
        assert!(data.authority_dir().is_dir());
        assert!(data.objects_dir().is_dir());
        assert!(data.index_dir().is_dir());
        assert!(!data.notes_dir().exists());
        assert!(!data.secrets_dir().exists());

        data.ensure_user_skeleton().unwrap();
        assert!(data.notes_dir().is_dir());
        assert!(data.secrets_dir().is_dir());
        assert_eq!(
            std::fs::read_to_string(data.gitignore_path()).unwrap(),
            ".grain/\n"
        );
    }

    fn data_dir(dir: &tempfile::TempDir) -> DataDir {
        DataDir::resolve_with(Some(dir.path()), None, None).unwrap()
    }

    #[test]
    fn gitignore_is_created_when_missing() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        assert!(!data.gitignore_path().exists());
        data.ensure_gitignore().unwrap();
        assert_eq!(
            std::fs::read_to_string(data.gitignore_path()).unwrap(),
            ".grain/\n"
        );
        // Idempotent: a second call leaves the bytes untouched.
        data.ensure_gitignore().unwrap();
        assert_eq!(
            std::fs::read_to_string(data.gitignore_path()).unwrap(),
            ".grain/\n"
        );
    }

    /// §D8: an existing `.gitignore` missing the entry is appended to without
    /// reordering or rewriting the user's lines.
    #[test]
    fn gitignore_preserves_user_content_and_appends_once() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let original = "node_modules/\n# 我的笔记\nnotes/private-*.md\n";
        std::fs::write(data.gitignore_path(), original).unwrap();

        data.ensure_gitignore().unwrap();
        let expected = format!("{original}.grain/\n");
        assert_eq!(
            std::fs::read_to_string(data.gitignore_path()).unwrap(),
            expected
        );

        // Idempotent: the second call must not append a duplicate.
        data.ensure_gitignore().unwrap();
        assert_eq!(
            std::fs::read_to_string(data.gitignore_path()).unwrap(),
            expected
        );
    }

    /// §D8: every documented equivalent spelling already present means "no
    /// change", byte-for-byte (content and order preserved).
    #[test]
    fn gitignore_equivalent_entries_are_not_duplicated() {
        let dir = tempdir().unwrap();
        for existing in [
            ".grain/\n",
            ".grain\n",
            "/.grain/\n",
            "/.grain\n",
            "user-a\n\n.grain/\nuser-b\n",
        ] {
            let data = data_dir(&dir);
            std::fs::write(data.gitignore_path(), existing).unwrap();
            data.ensure_gitignore().unwrap();
            assert_eq!(
                std::fs::read_to_string(data.gitignore_path()).unwrap(),
                existing,
                "existing equivalent entry must not be duplicated: {existing:?}"
            );
        }
    }

    /// Comments and unrelated patterns do not count as ignoring `.grain/`.
    #[test]
    fn gitignore_comment_and_unrelated_patterns_do_not_count() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let original = "# .grain/\ngrain/\nnotes/.grain/\n";
        std::fs::write(data.gitignore_path(), original).unwrap();
        data.ensure_gitignore().unwrap();
        assert_eq!(
            std::fs::read_to_string(data.gitignore_path()).unwrap(),
            format!("{original}.grain/\n")
        );
    }

    /// A file without a trailing newline keeps its last line intact (a
    /// separator newline is added before the new entry).
    #[test]
    fn gitignore_missing_final_newline_gets_separator() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        std::fs::write(data.gitignore_path(), "user-line").unwrap();
        data.ensure_gitignore().unwrap();
        assert_eq!(
            std::fs::read_to_string(data.gitignore_path()).unwrap(),
            "user-line\n.grain/\n"
        );
    }

    /// The first write path uses the same idempotent repair: an existing
    /// user-edited `.gitignore` survives `ensure_user_skeleton`.
    #[test]
    fn user_skeleton_keeps_existing_gitignore_content() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        std::fs::write(data.gitignore_path(), "*.tmp\n").unwrap();
        data.ensure_user_skeleton().unwrap();
        assert_eq!(
            std::fs::read_to_string(data.gitignore_path()).unwrap(),
            "*.tmp\n.grain/\n"
        );
        data.ensure_user_skeleton().unwrap();
        assert_eq!(
            std::fs::read_to_string(data.gitignore_path()).unwrap(),
            "*.tmp\n.grain/\n"
        );
    }

    #[test]
    fn relative_path_normalization_rejects_traversal() {
        assert_eq!(
            normalize_relative("notes/grain/a.md").unwrap(),
            "notes/grain/a.md"
        );
        assert_eq!(
            normalize_relative("notes\\grain\\a.md").unwrap(),
            "notes/grain/a.md"
        );
        assert_eq!(normalize_relative("./notes//a.md").unwrap(), "notes/a.md");
        assert!(normalize_relative("../etc/passwd").is_err());
        assert!(normalize_relative("/abs/path").is_err());
        assert!(normalize_relative("notes/../../x").is_err());
    }

    #[test]
    fn date_helpers_are_well_formed() {
        let date = today_utc();
        assert_eq!(date.len(), 10);
        assert_eq!(&date[4..5], "-");
        let stamp = now_drift_stamp();
        assert!(stamp.ends_with('Z'));
    }
}
