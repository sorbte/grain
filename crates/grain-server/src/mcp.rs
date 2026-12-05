//! P0 MCP tool surface: exactly the eight `kb_*` tools, consistent error and
//! `structuredContent` contract (`docs/architecture.md` §7.2), served through
//! rmcp 3.12.1 stateless Streamable HTTP (2026-07-28 only).
//!
//! All tool-level failures return HTTP 200 with `isError:true` and the stable
//! `错误 [E_XXX]: ...` text; only unroutable requests (unknown tool) become
//! JSON-RPC protocol errors. Mutations go through the same writer thread as IPC
//! and CLI management writes; reads run on the blocking pool.

use std::borrow::Cow;
use std::sync::Arc;

use grain_core::constants::{
    KB_TOOLS, LIST_LIMIT_MAX, MAX_BODY_BYTES, MAX_LIST_ITEMS, MAX_LIST_ITEM_CHARS, MAX_QUERY_CHARS,
    MAX_TITLE_CHARS, SEARCH_LIMIT_MAX,
};
use grain_core::error::GrainError;
use grain_core::manual::SKILL_TEXT;
use grain_core::search::{SearchOutcome, ZeroHit};
use grain_core::types::{
    DeleteOutcome, ListQuery, RenameInput, SearchQuery, StoreInput, StoreOutcome, UpdateInput,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
    ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde::Serialize;
use serde_json::{json, Value};

use crate::daemon::DaemonState;
use crate::writer::{run_blocking, WriteOp};

/// MCP server implementation name reported in `server/discover`.
pub const SERVER_NAME: &str = "grain";

/// One successful tool outcome: caller-visible text plus optional structured content.
struct ToolSuccess {
    text: String,
    structured: Option<Value>,
}

/// `kb_search` outcome: either a normal hit list, or the structured zero-hit
/// completeness payload from the real search (`§6.4`/§7.2).
enum SearchToolOutcome {
    Hits(ToolSuccess),
    ZeroHit(ZeroHit),
}

/// Build the stateless Streamable HTTP service for `/mcp`.
///
/// Config per §7.3: no legacy sessions, JSON responses, no event store (so
/// GET/DELETE are 405), loopback `allowed_hosts`, body limit from
/// `mcp.bodyMaxBytes`, and per-request protocol metadata required.
pub(crate) fn http_service(
    state: Arc<DaemonState>,
) -> StreamableHttpService<GrainMcp, LocalSessionManager> {
    let body_max = state.settings.mcp_body_max_bytes();
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .with_sse_retry(None)
        .with_allowed_hosts(["127.0.0.1", "localhost"])
        .with_max_request_body_bytes(body_max)
        .with_stateless_protocol_metadata_required(true);
    let factory_state = state;
    StreamableHttpService::new(
        move || Ok(GrainMcp::new(factory_state.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    )
}

/// The P0 MCP server handler (one instance per stateless request).
#[derive(Clone)]
pub(crate) struct GrainMcp {
    state: Arc<DaemonState>,
}

impl GrainMcp {
    fn new(state: Arc<DaemonState>) -> Self {
        Self { state }
    }

    async fn dispatch(
        &self,
        name: &str,
        arguments: JsonObject,
    ) -> Result<CallToolResult, McpError> {
        // `kb_search` is the only tool whose zero hit carries a structured
        // completeness payload, so it is shaped before the shared result path.
        if name == "kb_search" {
            let outcome = self.search(arguments).await;
            return Ok(match outcome {
                Ok(SearchToolOutcome::Hits(success)) => success_result(success),
                Ok(SearchToolOutcome::ZeroHit(zero_hit)) => zero_hit_result(&zero_hit),
                Err(error) => grain_error_result(&error),
            });
        }
        let outcome = match name {
            "kb_get" => self.get(arguments).await,
            "kb_list" => self.list(arguments).await,
            "kb_store" => self.store(arguments).await,
            "kb_update" => self.update(arguments).await,
            "kb_delete" => self.delete(arguments).await,
            "kb_rename" => self.rename(arguments).await,
            "kb_man" => self.man(arguments).await,
            other => {
                return Err(McpError::invalid_params(
                    format!("未知 MCP 工具：{other}"),
                    None,
                ))
            }
        };
        Ok(finish(outcome))
    }

    async fn search(&self, arguments: JsonObject) -> Result<SearchToolOutcome, GrainError> {
        reject_unknown_fields(&arguments, &["query", "project", "tags", "limit"])?;
        let query = required_string(&arguments, "query")?;
        if query.trim().is_empty() {
            return Err(invalid_field("query", "query 不能为空"));
        }
        if query.chars().count() > MAX_QUERY_CHARS {
            return Err(invalid_field(
                "query",
                format!("query 不能超过 {MAX_QUERY_CHARS} 个字符"),
            ));
        }
        let project = optional_string(&arguments, "project")?;
        let tags = optional_string_array(&arguments, "tags")?;
        let limit = optional_limit(&arguments, "limit", SEARCH_LIMIT_MAX)?;
        let request = SearchQuery {
            query,
            project,
            tags,
            limit,
        };
        let engine = self.state.engine.clone();
        // Detailed outcome: a zero hit keeps its real `index_stale` and
        // `substring_scan` values instead of being re-derived from the reason
        // string (`§6.4`/§7.2, design D4).
        let outcome =
            run_blocking(engine, move |engine| engine.search_notes_detailed(&request)).await?;
        let result = match outcome {
            SearchOutcome::ZeroHit(zero_hit) => return Ok(SearchToolOutcome::ZeroHit(zero_hit)),
            SearchOutcome::Hits(result) => result,
        };
        // `Hits` is only built for a non-empty hit list; keep this a debug
        // assertion rather than silently shaping an empty success.
        debug_assert!(!result.hits.is_empty(), "Hits outcome with no hits");
        let mut text = String::new();
        text.push_str(&format!(
            "共 {} 条命中（索引{}）：\n",
            result.total_hits,
            if result.index_stale {
                "可能不完整"
            } else {
                "完整"
            }
        ));
        for (index, hit) in result.hits.iter().enumerate() {
            text.push_str(&format!(
                "{}. {}（{}）\n   {}\n",
                index + 1,
                hit.title,
                hit.path,
                hit.snippet
            ));
        }
        Ok(SearchToolOutcome::Hits(ToolSuccess {
            text,
            structured: Some(serialize(&result)?),
        }))
    }

    async fn get(&self, arguments: JsonObject) -> Result<ToolSuccess, GrainError> {
        reject_unknown_fields(&arguments, &["path"])?;
        let path = required_path(&arguments)?;
        let engine = self.state.engine.clone();
        let note = run_blocking(engine, move |engine| engine.get_note(&path)).await?;
        Ok(ToolSuccess {
            text: note.body.clone(),
            structured: Some(serialize(&note)?),
        })
    }

    async fn list(&self, arguments: JsonObject) -> Result<ToolSuccess, GrainError> {
        reject_unknown_fields(&arguments, &["project", "tags", "limit", "offset"])?;
        let project = optional_string(&arguments, "project")?;
        let tags = optional_string_array(&arguments, "tags")?;
        let limit = optional_limit(&arguments, "limit", LIST_LIMIT_MAX)?;
        let offset = optional_offset(&arguments, "offset")?;
        let request = ListQuery {
            project,
            tags,
            limit,
            offset,
        };
        let engine = self.state.engine.clone();
        let result = run_blocking(engine, move |engine| engine.list_notes(&request)).await?;
        let mut text = format!(
            "共 {} 篇笔记（本页 {} 篇）：\n",
            result.total,
            result.notes.len()
        );
        for note in &result.notes {
            text.push_str(&format!("{}  {}\n", note.path, note.title));
        }
        Ok(ToolSuccess {
            text,
            structured: Some(serialize(&result)?),
        })
    }

    async fn store(&self, arguments: JsonObject) -> Result<ToolSuccess, GrainError> {
        reject_unknown_fields(
            &arguments,
            &[
                "title", "project", "keywords", "type", "tags", "body", "created",
            ],
        )?;
        let mut arguments = arguments;
        let title = take_required_string(&mut arguments, "title")?;
        validate_title(&title)?;
        let project = take_required_string(&mut arguments, "project")?;
        validate_project(&project)?;
        let keywords = take_required_string_array(&mut arguments, "keywords")?;
        validate_list("keywords", &keywords)?;
        let tags = take_optional_string_array(&mut arguments, "tags")?.unwrap_or_default();
        validate_list("tags", &tags)?;
        let note_type = take_optional_string(&mut arguments, "type")?;
        // `body` is the large field: take it out of the request object instead
        // of cloning the (validated, but possibly 8 MiB) JSON string.
        let body = take_optional_string(&mut arguments, "body")?.unwrap_or_default();
        validate_body(&body)?;
        let created = take_optional_string(&mut arguments, "created")?;
        let input = StoreInput {
            title,
            project,
            keywords,
            note_type,
            tags,
            body,
            created,
        };
        let value = self.state.writer.submit(WriteOp::Store(input)).await?;
        let outcome: StoreOutcome = decode(&value)?;
        Ok(ToolSuccess {
            text: format!("{}: {}", action_text(outcome.action), outcome.path),
            structured: Some(serialize(&outcome)?),
        })
    }

    async fn update(&self, arguments: JsonObject) -> Result<ToolSuccess, GrainError> {
        reject_unknown_fields(
            &arguments,
            &["path", "title", "type", "tags", "keywords", "body"],
        )?;
        let mut arguments = arguments;
        let path = take_required_path(&mut arguments)?;
        let title = take_optional_string(&mut arguments, "title")?;
        if let Some(title) = &title {
            validate_title(title)?;
        }
        let note_type = take_optional_string(&mut arguments, "type")?;
        let tags = take_optional_string_array(&mut arguments, "tags")?;
        if let Some(tags) = &tags {
            validate_list("tags", tags)?;
        }
        let keywords = take_optional_string_array(&mut arguments, "keywords")?;
        if let Some(keywords) = &keywords {
            validate_list("keywords", keywords)?;
        }
        // Move the large body field instead of cloning it (design D4).
        let body = take_optional_string(&mut arguments, "body")?;
        if let Some(body) = &body {
            validate_body(body)?;
        }
        let input = UpdateInput {
            path,
            title,
            note_type,
            tags,
            keywords,
            body,
        };
        if !input.has_changes() {
            return Err(invalid_field(
                "title",
                "kb_update 至少需要 title/type/tags/keywords/body 中的一项",
            ));
        }
        let value = self.state.writer.submit(WriteOp::Update(input)).await?;
        let outcome: StoreOutcome = decode(&value)?;
        Ok(ToolSuccess {
            text: format!("{}: {}", action_text(outcome.action), outcome.path),
            structured: Some(serialize(&outcome)?),
        })
    }

    async fn rename(&self, arguments: JsonObject) -> Result<ToolSuccess, GrainError> {
        reject_unknown_fields(&arguments, &["path", "title", "project"])?;
        let path = required_path(&arguments)?;
        let title = optional_string(&arguments, "title")?;
        if let Some(title) = &title {
            validate_title(title)?;
        }
        let project = optional_string(&arguments, "project")?;
        if let Some(project) = &project {
            validate_project(project)?;
        }
        let input = RenameInput {
            path,
            title,
            project,
        };
        if !input.has_changes() {
            return Err(invalid_field(
                "title",
                "kb_rename 至少需要 title 或 project 中的一项",
            ));
        }
        let value = self.state.writer.submit(WriteOp::Rename(input)).await?;
        let outcome: StoreOutcome = decode(&value)?;
        Ok(ToolSuccess {
            text: format!("{}: {}", action_text(outcome.action), outcome.path),
            structured: Some(serialize(&outcome)?),
        })
    }

    async fn delete(&self, arguments: JsonObject) -> Result<ToolSuccess, GrainError> {
        reject_unknown_fields(&arguments, &["path"])?;
        let path = required_path(&arguments)?;
        let value = self.state.writer.submit(WriteOp::Delete(path)).await?;
        let outcome: DeleteOutcome = decode(&value)?;
        Ok(ToolSuccess {
            text: format!("已删除 {}（回收站 {}）", outcome.path, outcome.trash_id),
            structured: Some(serialize(&outcome)?),
        })
    }

    async fn man(&self, arguments: JsonObject) -> Result<ToolSuccess, GrainError> {
        reject_unknown_fields(&arguments, &[])?;
        Ok(ToolSuccess {
            text: SKILL_TEXT.to_string(),
            structured: None,
        })
    }
}

impl ServerHandler for GrainMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(SERVER_NAME, grain_core::version()))
            .with_instructions(
                "Grain 本地优先知识库。P0 提供 8 个 kb_* 工具；调用 kb_man 获取完整使用手册。",
            )
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        // Stateless 2026-07-28 only: no legacy `initialize` negotiation (§8.4).
        Cow::Borrowed(&[ProtocolVersion::V_2026_07_28])
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tool_by_name(name)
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
        let name = request.name.to_string();
        let arguments = request.arguments.unwrap_or_default();
        let result = self.dispatch(&name, arguments).await?;
        Ok(result.into())
    }
}

// ---------------------------------------------------------------------------
// P0 tool surface
// ---------------------------------------------------------------------------

/// The eight P0 tools, in contract order.
pub(crate) fn tools() -> Vec<Tool> {
    vec![
        tool_with(
            KB_TOOLS[0],
            "检索本地知识库；零命中按 reason 契约返回错误而不是空成功",
            search_schema(),
            true,
        ),
        tool_with(
            KB_TOOLS[1],
            "按相对路径读取整篇 Markdown 笔记",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "数据目录相对路径，如 notes/grain/demo.md" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            true,
        ),
        tool_with(
            KB_TOOLS[2],
            "分页列出笔记（按 path 升序）",
            json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "limit": { "type": "integer", "minimum": 1, "maximum": LIST_LIMIT_MAX },
                    "offset": { "type": "integer", "minimum": 0 }
                },
                "additionalProperties": false
            }),
            true,
        ),
        tool_with(
            KB_TOOLS[3],
            "新建笔记（title/project/keywords 必填）",
            json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "project": { "type": "string" },
                    "keywords": { "type": "array", "items": { "type": "string" } },
                    "type": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "body": { "type": "string" },
                    "created": { "type": "string" }
                },
                "required": ["title", "project", "keywords"],
                "additionalProperties": false
            }),
            false,
        ),
        tool_with(
            KB_TOOLS[4],
            "更新笔记字段（path + 至少一个字段；路径不变）",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "title": { "type": "string" },
                    "type": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "keywords": { "type": "array", "items": { "type": "string" } },
                    "body": { "type": "string" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            false,
        ),
        tool_with(
            KB_TOOLS[5],
            "删除笔记（移入回收站，可恢复）",
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
                "additionalProperties": false
            }),
            false,
        ),
        tool_with(
            KB_TOOLS[6],
            "重命名笔记（同时改路径与 frontmatter；title/project 至少一项）",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "title": { "type": "string" },
                    "project": { "type": "string" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            false,
        ),
        tool_with(
            KB_TOOLS[7],
            "输出 Grain 内置使用手册（与 grain skill 同源）",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            true,
        ),
    ]
}

fn tool_by_name(name: &str) -> Option<Tool> {
    tools().into_iter().find(|tool| tool.name == name)
}

pub(crate) fn search_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": { "type": "string" },
            "project": { "type": "string" },
            "tags": { "type": "array", "items": { "type": "string" } },
            "limit": { "type": "integer", "minimum": 1, "maximum": SEARCH_LIMIT_MAX }
        },
        "required": ["query"],
        "additionalProperties": false
    })
}

fn tool_with(name: &str, description: &'static str, schema: Value, read_only: bool) -> Tool {
    let schema = Arc::new(
        schema
            .as_object()
            .expect("tool schema must be a JSON object")
            .clone(),
    );
    let annotations = ToolAnnotations::new()
        .read_only(read_only)
        .destructive(!read_only && matches!(name, "kb_delete"))
        .idempotent(matches!(name, "kb_delete" | "kb_man"));
    Tool::new(name.to_string(), description, schema).with_annotations(annotations)
}

// ---------------------------------------------------------------------------
// Result shaping
// ---------------------------------------------------------------------------

fn success_result(success: ToolSuccess) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(success.text)]);
    result.structured_content = success.structured;
    result
}

fn grain_error_result(error: &GrainError) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!(
        "错误 [{}]: {}",
        error.code.as_str(),
        error.message
    ))])
}

/// Zero-hit `kb_search`: `isError:true` plus the honest structured payload.
///
/// The `indexStale`/`substringScan` values are mapped straight from the real
/// search state (`ZeroHit`), never re-derived from the reason string: a stale
/// index whose fallback really scanned reports `scanned` with `indexStale=true`.
fn zero_hit_result(zero_hit: &ZeroHit) -> CallToolResult {
    let error = grain_core::error::search_zero_hit(zero_hit.reason);
    let mut result = grain_error_result(&error);
    result.structured_content = Some(json!({
        "hits": [],
        "indexStale": zero_hit.index_stale,
        "substringScan": zero_hit.substring_scan.as_str(),
        "totalHits": zero_hit.total_hits
    }));
    result
}

/// Turn a non-search tool outcome into a [`CallToolResult`].
fn finish(outcome: Result<ToolSuccess, GrainError>) -> CallToolResult {
    match outcome {
        Ok(success) => success_result(success),
        Err(error) => grain_error_result(&error),
    }
}

/// Used by the contract tests to verify the exposed tool surface is exactly P0.
#[cfg(test)]
pub(crate) fn assert_p0_tool_surface(names: &[String]) -> bool {
    names.len() == KB_TOOLS.len()
        && KB_TOOLS
            .iter()
            .all(|name| names.iter().any(|value| value == name))
        && grain_core::constants::FORBIDDEN_P0_TOOLS
            .iter()
            .all(|forbidden| !names.iter().any(|value| value == forbidden))
}

fn serialize<T: Serialize>(value: &T) -> Result<Value, GrainError> {
    serde_json::to_value(value)
        .map_err(|error| GrainError::io_reason("mcp_encode", error.to_string()))
}

fn decode<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, GrainError> {
    serde_json::from_value(value.clone()).map_err(|error| {
        GrainError::io_reason("mcp_decode", format!("写操作结果格式非法: {error}"))
    })
}

fn action_text(action: grain_core::types::StoreAction) -> &'static str {
    use grain_core::types::StoreAction;
    match action {
        StoreAction::Created => "created",
        StoreAction::Updated => "updated",
        StoreAction::Renamed => "renamed",
    }
}

// ---------------------------------------------------------------------------
// Argument validation (runs before any data access)
// ---------------------------------------------------------------------------

fn invalid_field(field: &str, message: impl Into<String>) -> GrainError {
    GrainError::invalid_field(field, message)
}

fn reject_unknown_fields(arguments: &JsonObject, allowed: &[&str]) -> Result<(), GrainError> {
    for key in arguments.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(invalid_field(
                key,
                format!("未知参数：{key}（允许的参数：{}）", allowed.join(", ")),
            ));
        }
    }
    Ok(())
}

fn required_string(arguments: &JsonObject, field: &str) -> Result<String, GrainError> {
    match arguments.get(field) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(Value::Null) | None => Err(invalid_field(field, format!("缺少必填字段 {field}"))),
        Some(_) => Err(invalid_field(field, format!("{field} 必须是字符串"))),
    }
}

/// Take (move) a required string out of an owned argument object.
///
/// Same presence/type validation as [`required_string`], but the JSON string is
/// moved instead of cloned: used for the large `body` field on the write path so
/// an 8 MiB body is not duplicated before it reaches the writer (design D4).
fn take_required_string(arguments: &mut JsonObject, field: &str) -> Result<String, GrainError> {
    match arguments.remove(field) {
        Some(Value::String(value)) => Ok(value),
        Some(Value::Null) | None => Err(invalid_field(field, format!("缺少必填字段 {field}"))),
        Some(_) => Err(invalid_field(field, format!("{field} 必须是字符串"))),
    }
}

/// Take (move) an optional string out of an owned argument object.
fn take_optional_string(
    arguments: &mut JsonObject,
    field: &str,
) -> Result<Option<String>, GrainError> {
    match arguments.remove(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(invalid_field(field, format!("{field} 必须是字符串"))),
    }
}

/// Take (move) a required string array out of an owned argument object.
fn take_required_string_array(
    arguments: &mut JsonObject,
    field: &str,
) -> Result<Vec<String>, GrainError> {
    match arguments.remove(field) {
        None | Some(Value::Null) => Err(invalid_field(field, format!("缺少必填字段 {field}"))),
        Some(Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::String(value) => Ok(value),
                _ => Err(invalid_field(field, format!("{field} 的元素必须是字符串"))),
            })
            .collect(),
        Some(_) => Err(invalid_field(field, format!("{field} 必须是字符串数组"))),
    }
}

/// Take (move) an optional string array out of an owned argument object.
fn take_optional_string_array(
    arguments: &mut JsonObject,
    field: &str,
) -> Result<Option<Vec<String>>, GrainError> {
    match arguments.remove(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::String(value) => Ok(value),
                _ => Err(invalid_field(field, format!("{field} 的元素必须是字符串"))),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(invalid_field(field, format!("{field} 必须是字符串数组"))),
    }
}

/// Take a required note path and validate it (same contract as [`required_path`]).
fn take_required_path(arguments: &mut JsonObject) -> Result<String, GrainError> {
    let path = take_required_string(arguments, "path")?;
    validate_path(&path)?;
    Ok(path)
}

fn optional_string(arguments: &JsonObject, field: &str) -> Result<Option<String>, GrainError> {
    match arguments.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(invalid_field(field, format!("{field} 必须是字符串"))),
    }
}

fn optional_string_array(arguments: &JsonObject, field: &str) -> Result<Vec<String>, GrainError> {
    Ok(optional_string_array_optional(arguments, field)?.unwrap_or_default())
}

fn optional_string_array_optional(
    arguments: &JsonObject,
    field: &str,
) -> Result<Option<Vec<String>>, GrainError> {
    match arguments.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(
                    item.as_str().map(str::to_owned).ok_or_else(|| {
                        invalid_field(field, format!("{field} 的元素必须是字符串"))
                    })?,
                );
            }
            Ok(Some(out))
        }
        Some(_) => Err(invalid_field(field, format!("{field} 必须是字符串数组"))),
    }
}

fn optional_limit(
    arguments: &JsonObject,
    field: &str,
    max: usize,
) -> Result<Option<usize>, GrainError> {
    match arguments.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let number = value
                .as_u64()
                .ok_or_else(|| invalid_field(field, format!("{field} 必须是整数")))?;
            if number < 1 || number as u128 > max as u128 {
                return Err(invalid_field(
                    field,
                    format!("{field} 必须在 1..={max} 之间"),
                ));
            }
            Ok(Some(number as usize))
        }
    }
}

fn optional_offset(arguments: &JsonObject, field: &str) -> Result<Option<usize>, GrainError> {
    match arguments.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let number = value
                .as_u64()
                .ok_or_else(|| invalid_field(field, format!("{field} 必须是整数")))?;
            Ok(Some(number as usize))
        }
    }
}

fn required_path(arguments: &JsonObject) -> Result<String, GrainError> {
    let path = required_string(arguments, "path")?;
    validate_path(&path)?;
    Ok(path)
}

/// Local path guard so malformed paths are rejected before touching the store.
fn validate_path(path: &str) -> Result<(), GrainError> {
    if path.is_empty() {
        return Err(invalid_field("path", "path 不能为空"));
    }
    if path.len() > 1024 {
        return Err(invalid_field("path", "path 不能超过 1024 字节"));
    }
    if path.contains('\0') {
        return Err(invalid_field("path", "path 不能包含 NUL"));
    }
    if path.chars().any(|character| character.is_control()) {
        return Err(invalid_field("path", "path 不能包含控制字符"));
    }
    if path.starts_with('/') || path.starts_with('\\') {
        return Err(invalid_field("path", "path 必须是数据目录相对路径"));
    }
    let normalized = path.replace('\\', "/");
    if normalized
        .split('/')
        .any(|segment| segment == ".." || segment.is_empty())
    {
        return Err(invalid_field("path", "path 不能包含 .. 或空路径段"));
    }
    if normalized.starts_with(".grain/") || normalized.starts_with("secrets/.vault/") {
        return Err(invalid_field("path", "path 不能指向内部运行目录"));
    }
    Ok(())
}

fn validate_title(title: &str) -> Result<(), GrainError> {
    if title.trim().is_empty() {
        return Err(invalid_field("title", "title 不能为空"));
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(invalid_field(
            "title",
            format!("title 不能超过 {MAX_TITLE_CHARS} 个字符"),
        ));
    }
    if title.chars().any(|character| character.is_control()) {
        return Err(invalid_field("title", "title 不能包含控制字符"));
    }
    Ok(())
}

fn validate_project(project: &str) -> Result<(), GrainError> {
    if project.trim().is_empty() {
        return Err(invalid_field("project", "project 不能为空"));
    }
    if project.chars().any(|character| character.is_control()) {
        return Err(invalid_field("project", "project 不能包含控制字符"));
    }
    Ok(())
}

fn validate_list(field: &str, values: &[String]) -> Result<(), GrainError> {
    if values.len() > MAX_LIST_ITEMS {
        return Err(invalid_field(
            field,
            format!("{field} 不能超过 {MAX_LIST_ITEMS} 项"),
        ));
    }
    for value in values {
        if value.trim().is_empty() {
            return Err(invalid_field(field, format!("{field} 的元素不能为空")));
        }
        if value.chars().count() > MAX_LIST_ITEM_CHARS {
            return Err(invalid_field(
                field,
                format!("{field} 的单项不能超过 {MAX_LIST_ITEM_CHARS} 个字符"),
            ));
        }
        if value.chars().any(|character| character.is_control()) {
            return Err(invalid_field(field, format!("{field} 不能包含控制字符")));
        }
    }
    Ok(())
}

fn validate_body(body: &str) -> Result<(), GrainError> {
    let bytes = body.len();
    if bytes > MAX_BODY_BYTES {
        return Err(invalid_field(
            "body",
            format!("正文不能超过 {} MiB", MAX_BODY_BYTES / (1024 * 1024)),
        ));
    }
    for character in body.chars() {
        if character.is_control() && !matches!(character, '\n' | '\t' | '\r') {
            return Err(invalid_field(
                "body",
                "正文不能包含除换行、制表符、回车外的控制字符",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use grain_core::constants::FORBIDDEN_P0_TOOLS;

    #[test]
    fn surface_is_exactly_the_eight_p0_tools() {
        let names: Vec<String> = tools().iter().map(|tool| tool.name.to_string()).collect();
        assert_eq!(names.len(), 8);
        for name in KB_TOOLS {
            assert!(names.contains(&name.to_string()), "missing tool {name}");
        }
        for forbidden in FORBIDDEN_P0_TOOLS {
            assert!(
                !names.contains(&forbidden.to_string()),
                "forbidden tool {forbidden}"
            );
        }
        assert!(assert_p0_tool_surface(&names));
    }

    #[test]
    fn tool_schemas_are_objects_without_extra_properties() {
        for tool in tools() {
            let schema = tool.schema_as_json_value();
            assert_eq!(schema["type"], "object", "{}", tool.name);
            assert_eq!(schema["additionalProperties"], false, "{}", tool.name);
            assert!(schema.get("properties").is_some(), "{}", tool.name);
        }
    }

    #[test]
    fn path_validation_rejects_traversal_and_absolute_paths() {
        assert!(validate_path("notes/grain/demo.md").is_ok());
        assert!(validate_path("../escape.md").is_err());
        assert!(validate_path("/etc/passwd").is_err());
        assert!(validate_path("notes//a.md").is_err());
        assert!(validate_path(".grain/daemon.json").is_err());
        assert!(validate_path("secrets/.vault/meta.json").is_err());
        assert!(validate_path("bad\0path").is_err());
    }

    #[test]
    fn argument_validation_rejects_malformed_inputs() {
        let empty = JsonObject::new();
        assert!(required_string(&empty, "path").is_err());
        let wrong = json!({ "path": 42 }).as_object().unwrap().clone();
        assert!(required_string(&wrong, "path").is_err());
        let unknown = json!({ "path": "notes/a.md", "evil": true })
            .as_object()
            .unwrap()
            .clone();
        assert!(reject_unknown_fields(&unknown, &["path"]).is_err());
        let over = json!({ "limit": 1000 }).as_object().unwrap().clone();
        assert!(optional_limit(&over, "limit", SEARCH_LIMIT_MAX).is_err());
        let zero = json!({ "limit": 0 }).as_object().unwrap().clone();
        assert!(optional_limit(&zero, "limit", SEARCH_LIMIT_MAX).is_err());
    }

    #[test]
    fn body_validation_rejects_control_characters_and_oversize() {
        assert!(validate_body("普通正文\n第二行\t制表\r回车").is_ok());
        assert!(validate_body("bad\u{0007}bell").is_err());
        assert!(validate_body(&"x".repeat(MAX_BODY_BYTES + 1)).is_err());
    }

    /// Design D4 / §7.2: `structuredContent` maps the real completeness state,
    /// not a value re-derived from the reason string. The key regression is
    /// "index stale but the fallback actually scanned".
    #[test]
    fn zero_hit_structured_content_comes_from_real_search_state() {
        use grain_core::error::SearchReason;
        use grain_core::types::SubstringScan;

        let cases = [
            // (reason, index_stale, substring_scan): stale + completed scan.
            (
                SearchReason::IndexStale,
                true,
                SubstringScan::Scanned,
                "scanned",
            ),
            // pending/degraded with a skipped fallback.
            (
                SearchReason::IndexStale,
                true,
                SubstringScan::Skipped,
                "skipped",
            ),
            // fallback deliberately skipped.
            (
                SearchReason::FallbackSkipped,
                false,
                SubstringScan::Skipped,
                "skipped",
            ),
            // fallback budget exhausted.
            (
                SearchReason::FallbackTruncated,
                false,
                SubstringScan::Truncated,
                "truncated",
            ),
            // complete search with no results.
            (
                SearchReason::NoResults,
                false,
                SubstringScan::Scanned,
                "scanned",
            ),
        ];
        for (reason, index_stale, substring_scan, expected_scan) in cases {
            let zero_hit = ZeroHit {
                reason,
                index_stale,
                substring_scan,
                total_hits: 0,
            };
            let result = zero_hit_result(&zero_hit);
            assert_eq!(result.is_error, Some(true));
            let structured = result.structured_content.expect("structured content");
            assert_eq!(structured["hits"], json!([]));
            assert_eq!(structured["totalHits"], 0);
            assert_eq!(
                structured["indexStale"], index_stale,
                "{reason:?}: indexStale must be the real state"
            );
            assert_eq!(
                structured["substringScan"], expected_scan,
                "{reason:?}: substringScan must be the real fallback outcome"
            );
            let text = result.content[0]
                .as_text()
                .expect("text content")
                .text
                .clone();
            assert!(text.starts_with(&format!("错误 [E_NOT_FOUND]: {}", reason.message())));
            if reason != SearchReason::NoResults {
                assert!(
                    !text.contains("知识库没有"),
                    "{reason:?} must not claim the knowledge base is empty"
                );
            }
        }
    }

    #[test]
    fn completion_helper_marks_tool_errors_as_is_error() {
        let error = GrainError::invalid_field("title", "title 不能为空");
        let result = finish(Err(error));
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .expect("text content")
            .text
            .clone();
        assert!(text.starts_with("错误 [E_INVALID]:"));
    }

    #[test]
    fn success_result_carries_text_and_structured_content() {
        let success = ToolSuccess {
            text: "ok".into(),
            structured: Some(json!({ "path": "notes/a.md" })),
        };
        let result = success_result(success);
        assert_eq!(result.is_error, Some(false));
        assert!(result.structured_content.is_some());
        assert_eq!(result.content.len(), 1);
    }

    /// Task 7.3 / design D8: a REAL `kb_search` retrieval through the MCP handler
    /// whose fallback scan exhausts the documented time budget must report the
    /// honest `structuredContent.substringScan="truncated"` (not a re-derived
    /// value and not a plain zero hit).
    ///
    /// The fixture uses the production search path end-to-end: the MCP `dispatch`
    /// handler → `Engine::search_notes_detailed` → Tantivy main path (0 hits) →
    /// `notes_scan` substring fallback with `search.substringFallback=always` and
    /// the minimum allowed `search.substringAlwaysBudgetMs=10`. 24 x 1 MiB scan
    /// rows (plus one matching row sorted last) make the scan take far longer
    /// than 10 ms deterministically, while the matching row has no authoritative
    /// file, so the outcome is a zero hit with a truncated scan.
    #[tokio::test]
    async fn kb_search_reports_real_fallback_truncation() {
        use std::time::Duration;

        use grain_core::config::Settings;
        use grain_core::engine::Engine;
        use grain_core::index::{BuiltWith, IndexDoc, IndexHealth};
        use grain_core::layout::DataDir;
        use grain_core::types::IndexHealthState;

        use crate::daemon::DaemonState;
        use crate::logging::Logger;
        use crate::token::TokenManager;
        use crate::writer::WriterHandle;

        fn scan_doc(path: &str, scan_text: String) -> IndexDoc {
            IndexDoc {
                path: path.to_string(),
                project: "grain".to_string(),
                tags: Vec::new(),
                title_display: String::new(),
                keywords_display: String::new(),
                created: "2026-01-01".to_string(),
                updated: "2026-01-02".to_string(),
                note_type: None,
                title_tokens: String::new(),
                keywords_tokens: String::new(),
                body_tokens: String::new(),
                scan_text,
            }
        }

        let dir = tempfile::tempdir().expect("temp data dir");
        let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
        data.ensure_runtime().expect("runtime dirs");
        let mut settings = Settings::new();
        settings
            .set("search.substringFallback", json!("always"))
            .expect("valid fallback mode");
        settings
            .set("search.substringAlwaysBudgetMs", json!(10))
            .expect("valid minimum budget");
        let engine = Arc::new(
            Engine::open_with_settings(data.clone(), settings.clone()).expect("open engine"),
        );

        // 24 MiB of non-matching scan text + one matching row under the highest
        // path, so the SQLite `instr` scan runs over the whole table before the
        // single matching row is returned (debug builds measured ~35 ms).
        let big = "a".repeat(1024 * 1024);
        let mut docs: Vec<IndexDoc> = (0..24)
            .map(|index| scan_doc(&format!("notes/grain/a{index:02}.md"), big.clone()))
            .collect();
        docs.push(scan_doc("notes/grain/zz-needle.md", format!("{big}needle")));
        let built_with = BuiltWith::from_settings(&settings);
        let info = engine
            .index()
            .build_generation(1, docs, built_with, &settings)
            .expect("build generation");
        let mut health = IndexHealth::empty(built_with);
        health.state = IndexHealthState::Ok;
        health.doc_count = info.doc_count;
        health.segments = info.segments;
        engine
            .index()
            .activate_generation(&info, &health)
            .expect("activate generation");
        engine.set_index_ready(true);
        engine.mark_ready();

        let logger =
            Arc::new(Logger::open(&data.daemon_log_path(), 1024 * 1024, 2).expect("open logger"));
        let writer = WriterHandle::spawn(engine.clone(), Some(logger.clone())).expect("writer");
        let tokens = Arc::new(TokenManager::load_or_create(&data).expect("token"));
        let state = DaemonState::for_test(
            engine.clone(),
            writer.client(),
            tokens,
            logger,
            data.clone(),
        );
        let server = GrainMcp::new(state);
        let arguments = json!({ "query": "needle" })
            .as_object()
            .expect("arguments object")
            .clone();
        let result = server
            .dispatch("kb_search", arguments)
            .await
            .expect("kb_search dispatch");
        assert_eq!(
            result.is_error,
            Some(true),
            "a truncated zero hit must be isError"
        );
        let structured = result.structured_content.expect("structured content");
        assert_eq!(
            structured["substringScan"],
            json!("truncated"),
            "real fallback budget exhaustion must be reported honestly: {structured}"
        );
        assert_eq!(structured["indexStale"], json!(false));
        assert_eq!(structured["totalHits"], json!(0));
        assert_eq!(structured["hits"], json!([]));
        let text = result.content[0]
            .as_text()
            .expect("text content")
            .text
            .clone();
        assert!(
            !text.contains("知识库没有"),
            "truncated scan must not claim the knowledge base is empty: {text}"
        );

        // Shut the writer thread down deterministically.
        let _ = writer.shutdown(Duration::from_secs(2));
    }
}
