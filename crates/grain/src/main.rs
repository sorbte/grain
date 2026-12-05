//! Single `grain` binary: dispatch CLI, daemon foreground runtime, stdio proxy
//! and the built-in benchmark (`docs/architecture.md` §4.1/§12).

use grain_cli::Mode;

fn main() {
    // Linux glibc: cap malloc arenas before any thread exists, so every
    // tokio/blocking thread inherits the cap (§9.1/D2). No-op on Windows/musl.
    grain_core::platform::tune_process_allocator();
    let entry = grain_cli::parse_entry();
    let code = match entry.mode {
        Mode::Run => grain_cli::execute(entry.cli),
        Mode::DaemonForeground => grain_server::run_foreground(entry.cli.data_dir.clone()),
        Mode::StdioProxy => grain_server::stdio_proxy::run(entry.cli.data_dir.clone()),
        Mode::Bench => {
            let options = entry
                .bench_options()
                .expect("bench mode always carries bench options");
            let json = matches!(
                &entry.cli.command,
                grain_cli::Command::Bench(bench) if bench.json
            );
            grain_bench::run_from_cli(options, json)
        }
    };
    std::process::exit(code);
}
