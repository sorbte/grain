//! Grain daemon library: single-writer runtime, local IPC, loopback HTTP
//! (`/health`, `/mcp`) and the `grain mcp stdio` proxy.
//!
//! The binary (`grain`) is the only consumer of this crate; the CLI talks to the
//! daemon through `grain_core::ipc_client` and never links this crate.

// `GrainError` is the single stable error type shared by CLI/IPC/MCP
// (`docs/architecture.md` §7.5); boxing it would change every surface's
// contract, so the large-`Err` lint is intentionally allowed crate-wide.
#![allow(clippy::result_large_err)]

pub mod daemon;
pub mod http;
pub mod ipc;
pub mod logging;
pub mod mcp;
pub mod stdio_proxy;

pub(crate) mod token;
pub(crate) mod writer;

pub(crate) mod sync_scheduler;

#[cfg(test)]
mod e2e_tests;

#[cfg(test)]
mod vault_tests;

/// Run the daemon in the foreground (used by `grain daemon start --foreground`
/// and indirectly by the detached background process).
pub fn run_foreground(data_dir: Option<std::path::PathBuf>) -> i32 {
    daemon::run_foreground(data_dir)
}
