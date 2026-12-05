//! Daemon log file with size-based rotation (`daemon.log(.1..N)`, appendix A).
//! Never logs tokens, secrets, request bodies or note content (§8.7).
//!
//! Rotation is best-effort: on Windows an externally held append handle (for
//! example the shell redirection used by `daemon start`) can block the rename.
//! In that case logging continues in the current file and a single
//! `rotation_failed` event is recorded instead of losing lines.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;

use grain_core::error::{GrainError, Result};

/// Maximum message length kept in a log line (bytes); longer messages are
/// truncated so a huge error string cannot bloat the log.
const MAX_MESSAGE_BYTES: usize = 2000;

struct LoggerInner {
    file: Option<File>,
    size: u64,
    rotation_warned: bool,
}

/// Append-only rotating log sink.
pub struct Logger {
    path: PathBuf,
    max_bytes: u64,
    keep_files: usize,
    inner: Mutex<LoggerInner>,
}

impl Logger {
    /// Open (or create) the log file in append mode.
    pub fn open(path: &Path, max_bytes: u64, keep_files: usize) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let (file, size) = open_append(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            max_bytes: max_bytes.max(1),
            keep_files: keep_files.max(1),
            inner: Mutex::new(LoggerInner {
                file: Some(file),
                size,
                rotation_warned: false,
            }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn info(&self, message: impl AsRef<str>) {
        self.write("INFO", message.as_ref());
    }

    pub fn warn(&self, message: impl AsRef<str>) {
        self.write("WARN", message.as_ref());
    }

    pub fn error(&self, message: impl AsRef<str>) {
        self.write("ERROR", message.as_ref());
    }

    /// Write one line, rotating first when the configured threshold is crossed.
    pub fn write(&self, level: &str, message: &str) {
        let line = format!(
            "{} {level} pid={} {}\n",
            timestamp_rfc3339(),
            std::process::id(),
            redact(message)
        );
        self.append_raw(&line);
    }

    /// Append one already-serialized structured event line (core `watch::log_event`
    /// events). Rotation and redaction are applied exactly like `write`, so core
    /// can no longer bypass `daemon.logMaxBytes` by appending directly.
    pub fn event_line(&self, line: &str) {
        let mut text = line.replace(['\n', '\r'], " ");
        if text.len() > MAX_MESSAGE_BYTES {
            let mut end = MAX_MESSAGE_BYTES;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        let redacted = redact(&text);
        self.append_raw(&format!("{redacted}\n"));
    }

    fn append_raw(&self, line: &str) {
        let mut inner = self.inner.lock();
        let line_len = line.len() as u64;
        if inner.size > 0 && inner.size + line_len > self.max_bytes {
            if let Err(error) = self.rotate_locked(&mut inner) {
                if !inner.rotation_warned {
                    inner.rotation_warned = true;
                    let warning = format!(
                        "{} WARN pid={} 日志轮转失败（保留当前文件继续追加）：{}\n",
                        timestamp_rfc3339(),
                        std::process::id(),
                        redact(&error.to_string())
                    );
                    if let Some(file) = inner.file.as_mut() {
                        let _ = file.write_all(warning.as_bytes());
                        let _ = file.flush();
                        inner.size += warning.len() as u64;
                    }
                }
            }
        }
        if let Some(file) = inner.file.as_mut() {
            if file.write_all(line.as_bytes()).is_ok() {
                let _ = file.flush();
                inner.size += line_len;
            }
        }
    }

    fn rotate_locked(&self, inner: &mut LoggerInner) -> Result<()> {
        // Close the current handle before renaming (required on Windows).
        inner.file = None;
        let base = &self.path;
        // Shift daemon.log.N -> daemon.log.N+1, dropping the oldest beyond keep.
        for index in (1..self.keep_files).rev() {
            let from = rotated_path(base, index);
            let to = rotated_path(base, index + 1);
            if from.exists() {
                let _ = std::fs::rename(&from, &to);
            }
        }
        let first = rotated_path(base, 1);
        if base.exists() {
            std::fs::rename(base, &first).map_err(|error| {
                GrainError::io_reason(
                    "log_rotate",
                    format!(
                        "轮转日志失败 {} -> {}: {error}",
                        base.display(),
                        first.display()
                    ),
                )
            })?;
        }
        let (file, size) = open_append(base)?;
        inner.file = Some(file);
        inner.size = size;
        Ok(())
    }
}

fn open_append(path: &Path) -> Result<(File, u64)> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| {
            GrainError::io_reason(
                "log_open",
                format!("打开日志文件失败 {}: {error}", path.display()),
            )
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    Ok((file, size))
}

fn rotated_path(base: &Path, index: usize) -> PathBuf {
    let mut name = base
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(format!(".{index}"));
    base.with_file_name(name)
}

fn timestamp_rfc3339() -> String {
    // Millisecond UTC timestamp without pulling chrono formatting details in.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let millis = now.subsec_millis();
    let (year, month, day, hour, minute, second) = civil_from_unix(secs as i64);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    // Howard Hinnant's civil_from_days algorithm (UTC).
    let days = secs.div_euclid(86_400);
    let remainder = secs.rem_euclid(86_400);
    let hour = (remainder / 3600) as u32;
    let minute = ((remainder % 3600) / 60) as u32;
    let second = (remainder % 60) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day, hour, minute, second)
}

/// Redact token-like values and strip control characters before logging.
///
/// The daemon never logs request bodies, tokens or note content by
/// construction; this is a defence-in-depth filter for accidental call sites.
pub fn redact(message: &str) -> String {
    let mut sanitized: String = message
        .chars()
        .map(|character| match character {
            '\n' | '\r' => ' ',
            character if character.is_control() => ' ',
            character => character,
        })
        .collect();
    // Redact any run of >=32 hex characters (token / key material).
    sanitized = redact_hex_runs(&sanitized);
    // Redact "Bearer xxx" / "token=xxx" style values.
    sanitized = redact_prefixed_values(&sanitized, "bearer ");
    sanitized = redact_prefixed_values(&sanitized, "token=");
    if sanitized.len() > MAX_MESSAGE_BYTES {
        let mut cut = MAX_MESSAGE_BYTES;
        while !sanitized.is_char_boundary(cut) {
            cut -= 1;
        }
        sanitized.truncate(cut);
        sanitized.push_str("…(truncated)");
    }
    sanitized
}

fn redact_hex_runs(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_hexdigit() {
            let start = index;
            while index < bytes.len() && bytes[index].is_ascii_hexdigit() {
                index += 1;
            }
            if index - start >= 32 {
                out.push_str("<redacted>");
            } else {
                out.push_str(&text[start..index]);
            }
        } else {
            let start = index;
            while index < bytes.len() && !bytes[index].is_ascii_hexdigit() {
                index += 1;
            }
            out.push_str(&text[start..index]);
        }
    }
    out
}

fn redact_prefixed_values(text: &str, prefix: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = lower[cursor..].find(prefix) {
        let start = cursor + relative;
        out.push_str(&text[cursor..start]);
        out.push_str(prefix);
        let value_start = start + prefix.len();
        let mut value_end = value_start;
        let value_bytes = text.as_bytes();
        while value_end < value_bytes.len()
            && !value_bytes[value_end].is_ascii_whitespace()
            && value_bytes[value_end] != b','
            && value_bytes[value_end] != b'"'
        {
            value_end += 1;
        }
        out.push_str("<redacted>");
        cursor = value_end;
    }
    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn appends_and_rotates() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("daemon.log");
        let logger = Logger::open(&path, 256, 2).unwrap();
        logger.info("first line");
        logger.info("second line");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("first line"));
        assert!(text.contains("second line"));

        // Force enough content to rotate at least twice.
        for index in 0..40 {
            logger.info(format!("padding line {index} {}", "x".repeat(40)));
        }
        assert!(path.exists());
        assert!(rotated_path(&path, 1).exists());
        // Oldest beyond keep_files is dropped.
        assert!(!rotated_path(&path, 3).exists());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("padding line 39"));
    }

    #[test]
    fn tokens_and_bodies_are_redacted() {
        let token = "a".repeat(64);
        let redacted = redact(&format!(
            "auth header Bearer {token} token={token} 正文内容"
        ));
        assert!(!redacted.contains(&token));
        assert!(redacted.contains("<redacted>"));
        assert!(!redacted.contains('\n'));
        let long = redact(&"x".repeat(5000));
        assert!(long.len() < 5000);
        assert!(long.ends_with("(truncated)"));
    }

    #[test]
    fn timestamp_is_well_formed() {
        let stamp = timestamp_rfc3339();
        assert_eq!(stamp.len(), 24, "{stamp}");
        assert!(stamp.ends_with('Z'));
    }
}
