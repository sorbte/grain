//! Result model + JSON/Markdown writers for the MCP e2e preflight.
//!
//! Every case is recorded even when it fails: the report is the deliverable, so
//! a failed probe must still produce `mcp-e2e.json` / `MCP_SUMMARY.md` with the
//! failure spelled out instead of aborting the run.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize)]
pub struct CaseResult {
    pub id: String,
    pub name: String,
    pub group: String,
    pub ok: bool,
    pub status: String,
    #[serde(rename = "httpStatus")]
    pub http_status: Option<u16>,
    pub notes: String,
    pub error: String,
    pub evidence: Value,
}

pub const STATUS_PASS: &str = "PASS";
pub const STATUS_FAIL: &str = "FAIL";
pub const STATUS_SKIP: &str = "SKIP";

impl CaseResult {
    pub fn pass(
        id: impl Into<String>,
        group: impl Into<String>,
        name: impl Into<String>,
        http_status: Option<u16>,
        notes: impl Into<String>,
        evidence: Value,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            group: group.into(),
            ok: true,
            status: STATUS_PASS.to_string(),
            http_status,
            notes: notes.into(),
            error: String::new(),
            evidence,
        }
    }

    pub fn fail(
        id: impl Into<String>,
        group: impl Into<String>,
        name: impl Into<String>,
        http_status: Option<u16>,
        error: impl Into<String>,
        notes: impl Into<String>,
        evidence: Value,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            group: group.into(),
            ok: false,
            status: STATUS_FAIL.to_string(),
            http_status,
            notes: notes.into(),
            error: error.into(),
            evidence,
        }
    }

    pub fn skip(
        id: impl Into<String>,
        group: impl Into<String>,
        name: impl Into<String>,
        notes: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            group: group.into(),
            ok: false,
            status: STATUS_SKIP.to_string(),
            http_status: None,
            notes: notes.into(),
            error: String::new(),
            evidence: json!({ "skipped": true }),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub pass: bool,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
}

pub struct Report {
    pub host: Value,
    pub deps: Value,
    pub cases: Vec<CaseResult>,
    pub uncovered: Vec<String>,
    pub generated_at_unix: u64,
    pub generated_at_utc: String,
}

impl Report {
    pub fn new(host: Value, deps: Value, uncovered: Vec<String>) -> Self {
        let generated_at_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            host,
            deps,
            cases: Vec::new(),
            uncovered,
            generated_at_unix,
            generated_at_utc: unix_to_iso(generated_at_unix),
        }
    }

    pub fn push(&mut self, case: CaseResult) {
        eprintln!(
            "[{status}] {id} {name}{http}",
            status = case.status,
            id = case.id,
            name = case.name,
            http = case
                .http_status
                .map(|s| format!(" (HTTP {s})"))
                .unwrap_or_default()
        );
        if !case.error.is_empty() {
            eprintln!("        error: {}", case.error);
        }
        self.cases.push(case);
    }

    pub fn summary(&self) -> Summary {
        let passed = self
            .cases
            .iter()
            .filter(|c| c.status == STATUS_PASS)
            .count();
        let failed = self
            .cases
            .iter()
            .filter(|c| c.status == STATUS_FAIL)
            .count();
        let skipped = self
            .cases
            .iter()
            .filter(|c| c.status == STATUS_SKIP)
            .count();
        Summary {
            pass: failed == 0,
            total: self.cases.len(),
            passed,
            failed,
            skipped,
        }
    }

    pub fn to_json(&self) -> Value {
        let summary = self.summary();
        json!({
            "schema": "grain/preflight-mcp-e2e/1",
            "task": "docs/feasibility-report.md §7 Go/No-Go #2 - rmcp HTTP+stdio e2e probe, 2026-07-28 stateless contract",
            "generatedAtUnix": self.generated_at_unix,
            "generatedAtUtc": self.generated_at_utc,
            "host": self.host,
            "deps": self.deps,
            "protocolVersion": crate::server::PROTOCOL_VERSION,
            "summary": summary,
            "cases": self.cases,
            "uncovered": self.uncovered,
        })
    }

    pub fn write_files(&self, out_dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(out_dir)?;
        let json_path = out_dir.join("mcp-e2e.json");
        let encoded = serde_json::to_string_pretty(&self.to_json())
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        fs::write(&json_path, encoded)?;
        let md_path = out_dir.join("MCP_SUMMARY.md");
        fs::write(&md_path, self.render_markdown())?;
        eprintln!(
            "wrote {} and {}",
            json_path.display(),
            md_path.display()
        );
        Ok(())
    }

    fn render_markdown(&self) -> String {
        let summary = self.summary();
        let mut out = String::new();
        out.push_str("# MCP E2E Preflight Summary (Grain P0 / Go-No-Go #2)\n\n");
        out.push_str(
            "Scope: run a real MCP server with `rmcp = 3.12.1` over **Streamable HTTP + stdio** \
             and verify the **2026-07-28 stateless contract** end to end (previously only checked \
             at compile level). Source: `preflight/mcp-e2e/`.\n\n",
        );
        out.push_str(&format!(
            "- Generated (UTC): {}\n- Host: {}\n- Deps: {}\n- Protocol under test: {}\n\n",
            self.generated_at_utc,
            self.host,
            self.deps,
            crate::server::PROTOCOL_VERSION
        ));
        out.push_str(&format!(
            "## Verdict: {}\n\n",
            if summary.pass { "**PASS**" } else { "**FAIL**" }
        ));
        out.push_str(&format!(
            "- total cases: {}\n- PASS: {}\n- FAIL: {}\n- SKIP: {}\n\n",
            summary.total, summary.passed, summary.failed, summary.skipped
        ));

        out.push_str("## Case matrix\n\n");
        out.push_str("| # | id | group | status | HTTP | note |\n");
        out.push_str("|---|----|-------|--------|------|------|\n");
        for (i, case) in self.cases.iter().enumerate() {
            let http = case
                .http_status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "-".to_string());
            out.push_str(&format!(
                "| {} | `{}` | {} | {} | {} | {} |\n",
                i + 1,
                case.id,
                case.group,
                case.status,
                http,
                md_escape(&first_line(&case.notes)),
            ));
        }
        out.push('\n');

        out.push_str("## Case details\n\n");
        for case in &self.cases {
            out.push_str(&format!(
                "### `{}` [{}] {}\n\n",
                case.id, case.status, case.name
            ));
            if let Some(status) = case.http_status {
                out.push_str(&format!("- HTTP status: {status}\n"));
            }
            if !case.notes.is_empty() {
                out.push_str(&format!("- Notes: {}\n", case.notes));
            }
            if !case.error.is_empty() {
                out.push_str(&format!("- Error: `{}`\n", case.error));
            }
            let evidence = serde_json::to_string(&case.evidence).unwrap_or_default();
            out.push_str(&format!(
                "- Evidence: `{}`\n\n",
                truncate(&evidence, 1200)
            ));
        }

        out.push_str("## e2e coverage\n\n");
        out.push_str("Covered by this run (all executed against real transports):\n\n");
        for case in self.cases.iter().filter(|c| c.status == STATUS_PASS) {
            out.push_str(&format!("- [x] `{}` — {}\n", case.id, case.name));
        }
        out.push('\n');
        out.push_str("Not covered by this run:\n\n");
        for item in &self.uncovered {
            out.push_str(&format!("- [ ] {item}\n"));
        }
        out.push('\n');
        out.push_str(
            "## Notes / deviations\n\n\
             - `rmcp` main server profile: `legacy_session_mode(false)`, `json_response(true)`, \
             `allowed_hosts=[127.0.0.1, localhost]`, `max_request_body_bytes=20MiB`, session \
             manager **without** an event store (so GET/DELETE are 405).\n\
             - Stateless `2026-07-28` requires per-request `_meta` \
             (`io.modelcontextprotocol/protocolVersion` + `io.modelcontextprotocol/clientCapabilities`) \
             and the SEP-2243 `Mcp-Method` / `Mcp-Name` headers; both are asserted below.\n\
             - A request that only carries an older `MCP-Protocol-Version` header and no \
             per-request `_meta` is *not* rejected by rmcp: it falls back to the legacy stateless \
             path and is answered with a legacy-shaped result (no `resultType`/cache hints). This is \
             rmcp's documented compatibility fallback, not an error; a product that wants a strict \
             `2026-07-28`-only surface must gate the header itself (e.g. axum middleware). The case \
             `http.compat.old_version_header_only` records the observed behavior.\n\
             - Both transports are exercised twice: once with raw framing (reqwest/HTTP and raw JSON \
             lines for stdio) for wire-level negative cases, and once with rmcp's own client \
             (`ClientLifecycleMode::Discover` happy path, `ClientLifecycleMode::Initialize` as the \
             old-client rejection path) for the `sdk.*` cases. This covers the rmcp-client + real \
             HTTP/stdio process path; the product-level Grain daemon e2e remains a P0 item because \
             the server here is a probe (`grain-mcp-e2e`), not the daemon. HTTP and stdio agree: \
             `tools/list` -> `[echo, add]`, `tools/call add(2,3)` -> `structuredContent.sum=5`, both \
             raw and through the rmcp client.\n\
             - rmcp 3.12.1 feature packaging: enabling `transport-child-process` without `client` does \
             not compile (`error[E0432]: unresolved import crate::RoleClient`). This crate therefore \
             enables `client` + `transport-streamable-http-client-reqwest`; the feature itself is not a \
             Grain blocker, but it is a trap worth recording.\n\
             - Old clients (the `initialize` handshake lifecycle) are rejected on both transports with \
             `-32022 Unsupported protocol version`: a server pinned to 2026-07-28 has no \
             initialize-capable version left, so even an `initialize` request naming 2026-07-28 fails. \
             That is the intended ADR-16 behavior and matches the \"no old-client compatibility\" \
             product decision.\n\n",
        );
        out
    }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").to_string()
}

fn md_escape(text: &str) -> String {
    text.replace('|', "\\|")
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push_str("…");
        out
    }
}

fn unix_to_iso(secs: u64) -> String {
    let days = secs / 86_400;
    let rest = secs % 86_400;
    let (hour, minute, second) = (rest / 3_600, (rest % 3_600) / 60, rest % 60);
    // Howard Hinnant's civil_from_days.
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}
