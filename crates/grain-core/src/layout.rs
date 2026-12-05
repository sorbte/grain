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
    pub fn ensure_user_skeleton(&self) -> Result<()> {
        std::fs::create_dir_all(self.notes_dir())
            .map_err(|error| GrainError::io_reason("", format!("创建 notes/ 失败: {error}")))?;
        std::fs::create_dir_all(self.secrets_dir())
            .map_err(|error| GrainError::io_reason("", format!("创建 secrets/ 失败: {error}")))?;
        let gitignore = self.gitignore_path();
        if !gitignore.exists() {
            platform::atomic_write(&gitignore, b".grain/\n")?;
        }
        Ok(())
    }

    /// True when the user skeleton exists (used by read-only commands to avoid
    /// creating it).
    pub fn has_user_skeleton(&self) -> bool {
        self.notes_dir().is_dir() && self.secrets_dir().is_dir()
    }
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
