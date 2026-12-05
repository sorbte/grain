//! `grain bench` wrapper (`docs/architecture.md` §9.3).
//!
//! The benchmark always runs against temporary directories and never touches a
//! user data directory or the user's daemon state.

use grain_core::bench::{self, BenchOptions, BenchReport};

/// Run the benchmark for the CLI. Returns the documented process exit code
/// (3 when a baseline comparison reports a regression, otherwise 0/1 on error).
pub fn run_from_cli(options: BenchOptions, json: bool) -> i32 {
    match bench::run(options) {
        Ok(report) => {
            print_report(&report, json);
            if report.regression.is_empty() {
                0
            } else {
                3
            }
        }
        Err(error) => {
            eprintln!("{error}");
            error.exit_code()
        }
    }
}

/// Print the report as JSON (machine contract) or a short human summary.
pub fn print_report(report: &BenchReport, json: bool) {
    if json {
        match serde_json::to_string_pretty(report) {
            Ok(text) => println!("{text}"),
            Err(error) => eprintln!("bench JSON 序列化失败: {error}"),
        }
        return;
    }
    println!(
        "docs={} corpus={}B index={}B build={}ms",
        report.docs, report.corpus_bytes, report.index_bytes, report.insert_ms
    );
    println!(
        "query p50={:.3}ms p95={:.3}ms cliHotP50={:.3}ms rss={:.1}MB",
        report.query_p50_ms, report.query_p95_ms, report.cli_hot_p50_ms, report.rss_mb
    );
    if !report.regression.is_empty() {
        println!("regressions:");
        for regression in &report.regression {
            println!(
                "  {} baseline={} current={} ratio={:.3}",
                regression.field, regression.baseline, regression.current, regression.ratio
            );
        }
    }
}
