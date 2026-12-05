//! Bearer token lifecycle (`docs/architecture.md` §4.6/§7.3/§8.4).
//!
//! The token is 32 random bytes rendered as 64 lowercase hex characters and
//! stored in `.grain/token` with restricted permissions (Linux `0600`, Windows
//! ACL). It is generated on the first successful daemon start, read on later
//! starts, and rotation atomically replaces both the file and the in-memory
//! value so the old token is rejected immediately.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::RwLock;
use rand::RngCore;

use grain_core::constants::TOKEN_BYTES;
use grain_core::error::{GrainError, Result};
use grain_core::layout::{now_rfc3339, DataDir};
use grain_core::platform;

/// Generated token length in hex characters (32 bytes).
pub const TOKEN_HEX_LEN: usize = TOKEN_BYTES * 2;

/// Constant-time byte comparison (length is not secret; no early exit on
/// content mismatch).
pub fn constant_time_eq(expected: &[u8], candidate: &[u8]) -> bool {
    let mut difference: u8 = (expected.len() ^ candidate.len()) as u8;
    let max = expected.len().max(candidate.len());
    for index in 0..max {
        let left = expected.get(index).copied().unwrap_or(0);
        let right = candidate.get(index).copied().unwrap_or(0);
        difference |= left ^ right;
    }
    difference == 0
}

/// Generate a fresh 32-byte token as 64 lowercase hex characters.
pub fn generate_token() -> String {
    let mut bytes = [0u8; TOKEN_BYTES];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// In-memory current token plus its on-disk backing file.
pub struct TokenManager {
    path: PathBuf,
    token: RwLock<Arc<String>>,
}

impl std::fmt::Debug for TokenManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenManager")
            .field("path", &self.path)
            .finish()
    }
}

impl TokenManager {
    /// Load `.grain/token`, generating and atomically writing a fresh token on
    /// first start. A malformed existing token is an actionable `E_IO` (we never
    /// silently replace a token that clients may be using).
    pub fn load_or_create(data_dir: &DataDir) -> Result<Self> {
        let path = data_dir.token_path();
        let token = match read_existing(&path)? {
            Some(token) => token,
            None => {
                let token = generate_token();
                write_token_file(&path, &token)?;
                token
            }
        };
        Ok(Self {
            path,
            token: RwLock::new(Arc::new(token)),
        })
    }

    /// Path of the token file (safe to expose; never expose the value).
    pub fn token_path(&self) -> &Path {
        &self.path
    }

    /// Current token value. Callers must not log or persist it.
    pub fn current(&self) -> Arc<String> {
        self.token.read().clone()
    }

    /// Constant-time verification of a presented token.
    pub fn verify(&self, candidate: &str) -> bool {
        let current = self.current();
        constant_time_eq(current.as_bytes(), candidate.as_bytes())
    }

    /// Rotate: write a new token atomically, then swap the in-memory value so
    /// the old token fails immediately. Returns the RFC3339 rotation time.
    pub fn rotate(&self) -> Result<String> {
        let rotated_at = now_rfc3339();
        let new_token = generate_token();
        // File first: if the write fails the in-memory token stays valid.
        write_token_file(&self.path, &new_token)?;
        *self.token.write() = Arc::new(new_token);
        Ok(rotated_at)
    }
}

fn read_existing(path: &Path) -> Result<Option<String>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(GrainError::io_reason(
                "token_read",
                format!("读取 token 失败 {}: {error}", path.display()),
            ))
        }
    };
    let token = text.trim().to_string();
    if token.len() != TOKEN_HEX_LEN || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(GrainError::io_reason(
            "token_corrupt",
            format!(
                "token 文件格式非法（应为 {TOKEN_HEX_LEN} 个十六进制字符）：{}；请删除该文件后重启 daemon（会使现有客户端凭据失效）",
                path.display()
            ),
        ));
    }
    Ok(Some(token.to_ascii_lowercase()))
}

fn write_token_file(path: &Path, token: &str) -> Result<()> {
    debug_assert_eq!(token.len(), TOKEN_HEX_LEN);
    platform::atomic_write(path, token.as_bytes())?;
    platform::set_private_perms(path, false)?;
    platform::verify_private(path, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn data_dir(dir: &tempfile::TempDir) -> DataDir {
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        data
    }

    #[test]
    fn generates_64_hex_and_reloads() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let manager = TokenManager::load_or_create(&data).unwrap();
        let token = manager.current();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(manager.verify(&token));
        assert!(!manager.verify("00"));

        let reloaded = TokenManager::load_or_create(&data).unwrap();
        assert_eq!(*reloaded.current(), *token);
        assert!(reloaded.verify(&token));
    }

    #[test]
    fn rotation_immediately_invalidates_old_token() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        let manager = TokenManager::load_or_create(&data).unwrap();
        let old = manager.current().to_string();
        let rotated_at = manager.rotate().unwrap();
        assert!(!rotated_at.is_empty());
        assert!(!manager.verify(&old));
        let new = manager.current().to_string();
        assert_ne!(old, new);
        assert!(manager.verify(&new));
        // The new token was persisted.
        let reloaded = TokenManager::load_or_create(&data).unwrap();
        assert!(reloaded.verify(&new));
    }

    #[test]
    fn corrupt_token_file_is_actionable_io_error() {
        let dir = tempdir().unwrap();
        let data = data_dir(&dir);
        std::fs::write(data.token_path(), "not-a-token").unwrap();
        let error = TokenManager::load_or_create(&data).unwrap_err();
        assert_eq!(error.code, grain_core::ErrorCode::Io);
        assert_eq!(error.reason(), Some("token_corrupt"));
    }

    #[test]
    fn constant_time_eq_handles_lengths() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"", b"a"));
    }

    #[test]
    fn generated_tokens_are_unique() {
        let first = generate_token();
        let second = generate_token();
        assert_ne!(first, second);
    }
}
