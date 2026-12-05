//! Records the exact resolved `rmcp` version into the binary so the e2e report
//! can prove which crate build actually ran (the Cargo.toml pin alone is not
//! evidence of the resolved graph).

use std::fs;

fn main() {
    let lock = fs::read_to_string("Cargo.lock").unwrap_or_default();
    let mut rmcp = "unknown".to_string();
    let mut deps: Vec<(String, String)> = Vec::new();
    for block in lock.split("[[package]]") {
        let name = block.lines().find_map(|line| {
            line.trim()
                .strip_prefix("name = \"")
                .and_then(|rest| rest.strip_suffix('"'))
                .map(str::to_owned)
        });
        let version = block.lines().find_map(|line| {
            line.trim()
                .strip_prefix("version = \"")
                .and_then(|rest| rest.strip_suffix('"'))
                .map(str::to_owned)
        });
        if let (Some(name), Some(version)) = (name, version) {
            if name == "rmcp" {
                rmcp = version.clone();
            }
            if matches!(
                name.as_str(),
                "rmcp" | "rmcp-macros" | "tokio" | "axum" | "reqwest" | "serde_json"
            ) {
                deps.push((name, version));
            }
        }
    }
    println!("cargo:rustc-env=RMCP_RESOLVED_VERSION={rmcp}");
    let deps = deps
        .iter()
        .map(|(n, v)| format!("{n}={v}"))
        .collect::<Vec<_>>()
        .join(" ");
    println!("cargo:rustc-env=RMCP_RESOLVED_DEPS={deps}");
    println!("cargo:rerun-if-changed=Cargo.lock");
}
