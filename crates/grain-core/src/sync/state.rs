//! `sync-state.json`: runtime sync state (`docs/architecture.md` §5.11/§6.7).
//!
//! Shape: `{v,backend,lastRun,lastCommit,lastPullAt,lastPushAt,updatedAt,syncWindow?}`
//! with `syncWindow={startedAt,preHead,pathCount,paths}`: `pathCount` is the total
//! number of affected paths, while `paths` is only a bounded display sample (≤100);
//! the convergence set is always recomputed from `preHead..HEAD` and is never read
//! back from this file. Runtime/resettable state (§5.1):
//! a missing file means "no sync history yet", and a corrupt file or a future
//! `v` is logged and treated as an empty state instead of blocking startup.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{GrainError, Result};
use crate::platform;

/// Current `sync-state.json` format version.
pub const SYNC_STATE_VERSION: u32 = 1;

/// Persisted pull window (`§6.7`/`§6.13.1`).
///
/// Only a bounded sample of paths is persisted (`paths`, ≤100) plus the total
/// affected-path count (`pathCount`); the **convergence set is always recomputed**
/// from `preHead..HEAD` through the streamed path-list channel and never read back
/// from this file (`§6.7`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncWindow {
    pub started_at: String,
    /// `None` when the repository had no commit when the window was written.
    #[serde(default)]
    pub pre_head: Option<String>,
    /// Total number of affected paths (`paths` is only a bounded sample).
    #[serde(default)]
    pub path_count: usize,
    /// Bounded sample for `sync status`/diagnostics (≤[`super::WINDOW_PATH_SAMPLE`]).
    #[serde(default)]
    pub paths: Vec<String>,
}

impl SyncWindow {
    /// Normalize a loaded window: old files persisted the full candidate list
    /// (`paths`) without `pathCount`, so derive the count from it and cut the
    /// sample down to the documented bound. A corrupt/oversized sample never
    /// becomes the convergence set either way.
    pub fn normalize(&mut self) {
        if self.path_count == 0 && !self.paths.is_empty() {
            self.path_count = self.paths.len();
        }
        if self.paths.len() > super::WINDOW_PATH_SAMPLE {
            self.paths.truncate(super::WINDOW_PATH_SAMPLE);
        }
    }
}

/// Last run result persisted for `sync status.last`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncLastRun {
    pub at: String,
    pub op: String,
    pub result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Parsed `sync-state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncState {
    pub v: u32,
    #[serde(default)]
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<SyncLastRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pull_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_push_at: Option<String>,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_window: Option<SyncWindow>,
}

impl Default for SyncState {
    fn default() -> Self {
        Self {
            v: SYNC_STATE_VERSION,
            backend: "none".to_string(),
            last_run: None,
            last_commit: None,
            last_pull_at: None,
            last_push_at: None,
            updated_at: String::new(),
            sync_window: None,
        }
    }
}

impl SyncState {
    pub fn new(backend: &str) -> Self {
        Self {
            backend: backend.to_string(),
            updated_at: crate::layout::now_rfc3339(),
            ..Self::default()
        }
    }

    /// Serialize deterministically (pretty JSON + trailing newline) so a
    /// load/save round trip is byte-stable.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| GrainError::io_reason("sync_state_encode", error.to_string()))?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    /// Atomic write (same-directory temporary + fsync + rename; Linux also fsyncs
    /// `.grain/`, §5.11).
    pub fn save(&self, path: &Path) -> Result<()> {
        let bytes = self.to_bytes()?;
        platform::atomic_write(path, &bytes)
    }
}

/// Result of loading the state file, including non-fatal warnings to log.
#[derive(Debug, Clone, Default)]
pub struct LoadedSyncState {
    pub state: SyncState,
    /// `state_corrupt`, `state_version_unsupported` (logged, never fatal).
    pub warnings: Vec<String>,
}

impl LoadedSyncState {
    fn empty() -> Self {
        Self {
            state: SyncState::default(),
            warnings: Vec::new(),
        }
    }
}

/// Load `sync-state.json`; missing/corrupt/high-version never fails startup.
pub fn load(path: &Path) -> LoadedSyncState {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return LoadedSyncState::empty()
        }
        Err(_) => {
            return LoadedSyncState {
                state: SyncState::default(),
                warnings: vec!["state_unreadable".to_string()],
            }
        }
    };
    let parsed: SyncState = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(_) => {
            return LoadedSyncState {
                state: SyncState::default(),
                warnings: vec!["state_corrupt".to_string()],
            }
        }
    };
    if parsed.v > SYNC_STATE_VERSION {
        return LoadedSyncState {
            state: SyncState::default(),
            warnings: vec!["state_version_unsupported".to_string()],
        };
    }
    if parsed.v < SYNC_STATE_VERSION {
        return LoadedSyncState {
            state: SyncState::default(),
            warnings: vec!["state_version_unknown".to_string()],
        };
    }
    let mut state = parsed;
    if let Some(window) = state.sync_window.as_mut() {
        window.normalize();
    }
    LoadedSyncState {
        state,
        warnings: Vec::new(),
    }
}
