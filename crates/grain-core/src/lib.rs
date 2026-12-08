//! Grain domain layer.
//!
//! Dependency direction (`docs/architecture.md` §4.2):
//! `grain / grain-cli / grain-server -> grain-core`; this crate never depends on
//! the server or CLI crates. Platform-specific OS calls live in `platform`.

pub mod bench;
pub mod config;
pub mod constants;
pub mod engine;
pub mod error;
pub mod ipc_client;
pub mod layout;
pub mod manual;
pub mod notes;
pub mod platform;
pub mod protocol;
pub mod types;
pub mod vault;

pub mod audit;
pub mod authority;
pub mod backup;
pub mod doctor;
pub mod index;
pub mod objects;
pub mod recovery;
pub mod search;
pub mod secrets;
pub mod storage;
pub mod sync;
pub mod watch;

pub use config::Settings;
pub use engine::Engine;
pub use error::{ErrorCode, GrainError, Result};
pub use layout::DataDir;
pub use types::*;

/// Crate version string (`grain --version`, `/health.version`, MCP server info).
pub fn version() -> &'static str {
    constants::VERSION
}
