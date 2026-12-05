//! Grain P0 preflight binary: MCP end-to-end probe (Go/No-Go #2).
//!
//! Modes:
//! - `grain-mcp-e2e` (no args): run the full HTTP + stdio e2e suite, write
//!   `preflight/results/mcp-e2e.json` + `MCP_SUMMARY.md`, exit 0 only when every
//!   planned case passed.
//! - `grain-mcp-e2e --serve-http <default|metadata-required>`: run the probe MCP
//!   server over Streamable HTTP on an ephemeral loopback port; prints one
//!   `GRAIN_E2E_LISTEN <url>` line on stdout.
//! - `grain-mcp-e2e --stdio`: run the same handler over stdio (JSON-RPC frames
//!   on stdout only; diagnostics on stderr).

mod e2e;
mod report;
mod server;

use std::process::ExitCode;

use server::Profile;

fn usage() -> &'static str {
    "usage:\n  grain-mcp-e2e                 run the HTTP+stdio e2e suite and write preflight/results\n  grain-mcp-e2e --serve-http <default|metadata-required>\n  grain-mcp-e2e --stdio\n"
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("failed to create tokio runtime: {error}");
            return ExitCode::from(2);
        }
    };

    match args.get(1).map(String::as_str) {
        None | Some("--run-e2e") => {
            let code = runtime.block_on(e2e::run_all());
            ExitCode::from(code)
        }
        Some("--serve-http") => {
            let profile = match args.get(2).map(String::as_str) {
                Some(value) => match Profile::parse(value) {
                    Some(profile) => profile,
                    None => {
                        eprintln!("unknown HTTP profile {value:?}\n{}", usage());
                        return ExitCode::from(2);
                    }
                },
                None => {
                    eprintln!("--serve-http requires a profile\n{}", usage());
                    return ExitCode::from(2);
                }
            };
            match runtime.block_on(server::run_http(profile)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("HTTP server error: {error:#}");
                    ExitCode::from(2)
                }
            }
        }
        Some("--stdio") => match runtime.block_on(server::run_stdio()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("stdio server error: {error:#}");
                ExitCode::from(2)
            }
        },
        Some("--help") | Some("-h") => {
            print!("{}", usage());
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument {other:?}\n{}", usage());
            ExitCode::from(2)
        }
    }
}
