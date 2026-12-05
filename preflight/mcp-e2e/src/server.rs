//! Minimal MCP server used as the subject under test.
//!
//! Two transports, one handler:
//! - Streamable HTTP on `127.0.0.1:0` (`--serve-http <profile>`), stateless
//!   2026-07-28 contract: no session manager event store, no `initialize`,
//!   per-request `_meta`, JSON responses.
//! - stdio (`--stdio`), same handler and the same 2026-07-28-only version list;
//!   the client opens the lifecycle with per-request `_meta` (SEP-2567) instead
//!   of `initialize`.
//!
//! Tools are intentionally trivial (`echo`, `add`) so every assertion in the
//! e2e driver is about protocol shape, not business logic.

use std::borrow::Cow;
use std::io::Write;
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::json;

/// The only protocol revision this probe server claims to implement.
pub const PROTOCOL_VERSION: &str = "2026-07-28";

/// HTTP server profiles exercised by the e2e driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// Required 2026-07-28 shape from the task: `legacy_session_mode(false)`,
    /// `json_response(true)`, allowed hosts, 20 MiB body cap, no event store.
    Default,
    /// Same, plus `stateless_protocol_metadata_required(true)` (Go/No-Go #2g).
    MetadataRequired,
}

impl Profile {
    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Default => "default",
            Profile::MetadataRequired => "metadata-required",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "default" => Some(Profile::Default),
            "metadata-required" => Some(Profile::MetadataRequired),
            _ => None,
        }
    }
}

fn schema(value: serde_json::Value) -> Arc<JsonObject> {
    Arc::new(
        value
            .as_object()
            .expect("tool input schema is a JSON object")
            .clone(),
    )
}

fn tools() -> Vec<Tool> {
    vec![
        Tool::new(
            "echo",
            "Echo back the supplied text",
            schema(json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "text to echo" }
                },
                "required": ["text"],
                "additionalProperties": false
            })),
        ),
        Tool::new(
            "add",
            "Add two integers",
            schema(json!({
                "type": "object",
                "properties": {
                    "a": { "type": "integer", "description": "first addend" },
                    "b": { "type": "integer", "description": "second addend" }
                },
                "required": ["a", "b"],
                "additionalProperties": false
            })),
        ),
    ]
}

/// The server under test. One instance per request on the HTTP path.
#[derive(Clone, Copy, Default)]
pub struct GrainServer;

impl ServerHandler for GrainServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("grain-mcp-e2e", "0.1.0"))
            .with_instructions("Grain P0 preflight probe server: echo/add only")
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        // Go/No-Go #2: only the 2026-07-28 stateless revision is advertised.
        Cow::Borrowed(&[ProtocolVersion::V_2026_07_28])
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools().into_iter().find(|tool| tool.name == name)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let arguments = request.arguments.unwrap_or_default();
        match request.name.as_ref() {
            "echo" => {
                let text = arguments
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        McpError::invalid_params("missing string argument `text`", None)
                    })?;
                let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
                result.structured_content = Some(json!({ "echo": text }));
                Ok(result.into())
            }
            "add" => {
                let a = arguments
                    .get("a")
                    .and_then(serde_json::Value::as_i64)
                    .ok_or_else(|| {
                        McpError::invalid_params("missing integer argument `a`", None)
                    })?;
                let b = arguments
                    .get("b")
                    .and_then(serde_json::Value::as_i64)
                    .ok_or_else(|| {
                        McpError::invalid_params("missing integer argument `b`", None)
                    })?;
                let sum = a + b;
                let mut result = CallToolResult::success(vec![ContentBlock::text(sum.to_string())]);
                result.structured_content = Some(json!({ "sum": sum }));
                Ok(result.into())
            }
            other => Err(McpError::invalid_params(
                format!("unknown tool `{other}`"),
                None,
            )),
        }
    }
}

/// Build the Streamable HTTP tower service for `profile`.
///
/// Deliberately no event store on the session manager: with
/// `legacy_session_mode(false)` (and no replay store) the transport must answer
/// `GET`/`DELETE /mcp` with 405. This is exactly what the 2026-07-28 stateless
/// contract expects.
pub fn http_service(profile: Profile) -> StreamableHttpService<GrainServer, LocalSessionManager> {
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .with_sse_retry(None)
        .with_allowed_hosts(["127.0.0.1", "localhost"])
        .with_max_request_body_bytes(20 * 1024 * 1024)
        .with_stateless_protocol_metadata_required(profile == Profile::MetadataRequired);

    StreamableHttpService::new(
        || Ok(GrainServer),
        Arc::new(LocalSessionManager::default()),
        config,
    )
}

/// Serve Streamable HTTP on an ephemeral loopback port.
///
/// Prints a single machine-readable line with the bound URL and flushes it, so
/// the e2e driver (a separate process) can discover the real port. Nothing else
/// is ever written to stdout in this mode.
pub async fn run_http(profile: Profile) -> anyhow::Result<()> {
    let service = http_service(profile);
    let router = axum::Router::new().route_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    println!("GRAIN_E2E_LISTEN http://{address}/mcp");
    std::io::stdout().flush()?;
    axum::serve(listener, router).await?;
    Ok(())
}

/// Serve the same handler over stdio.
///
/// The 2026-07-28 lifecycle has no `initialize`: the client's first committing
/// request carries `_meta`, and rmcp's stdio server loop selects the inline
/// lifecycle from it. EOF on stdin is a normal termination and must exit 0.
pub async fn run_stdio() -> anyhow::Result<()> {
    let served = rmcp::serve_server(GrainServer, rmcp::transport::stdio()).await;
    match served {
        Ok(running) => {
            // Ignore the quit reason: EOF and cancellation are both normal for
            // a probe server driven by an external test harness.
            let _ = running.waiting().await;
        }
        Err(error) => {
            // stderr only: stdout is reserved for JSON-RPC frames.
            eprintln!("grain-mcp-e2e stdio: serve ended before init: {error}");
        }
    }
    Ok(())
}
