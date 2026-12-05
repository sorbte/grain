//! HTTP surface: `GET /health` (unauthenticated) and `POST /mcp` (Bearer,
//! rmcp 3.12.1 stateless 2026-07-28). Loopback only (`docs/architecture.md` §7.3).
//!
//! The router binds `127.0.0.1` only. `/mcp` carries three app-level guards
//! before rmcp dispatch, evaluated in this contract order:
//! - bearer token verification in constant time (missing/wrong => `401 E_AUTH`).
//!   Auth always runs first, so an unauthenticated request gets 401 even while
//!   the daemon is stopping (`mcp-interface` spec R5);
//! - shutdown gate for authenticated requests (`503 E_BUSY`, §4.3 step 1);
//! - protocol version gate: any `MCP-Protocol-Version` below 2026-07-28 is
//!   rejected with `400 -32022` instead of being served as a legacy session.
//!
//! rmcp itself enforces the remaining mandatory headers (`Mcp-Method`,
//! `Mcp-Name`, per-request `_meta`), GET/DELETE `405`, Host allow-listing and
//! the request body cap.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use grain_core::constants::PROTOCOL_VERSION;
use grain_core::error::GrainError;
use serde_json::json;

use crate::daemon::DaemonState;
use crate::token::TokenManager;

/// Build the axum router for the daemon HTTP surface.
pub(crate) fn router(state: Arc<DaemonState>) -> Router {
    let mcp = crate::mcp::http_service(state.clone());
    Router::new()
        .route("/health", get(health))
        .route_service("/mcp", mcp)
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// `GET /health`: unauthenticated liveness/readiness body; never exposes paths,
/// tokens or note content.
async fn health(State(state): State<Arc<DaemonState>>) -> Response {
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.health()).await {
        Ok(health) => Json(health).into_response(),
        Err(error) => {
            let grain = GrainError::io_reason("health", format!("读取健康状态失败: {error}"));
            state
                .logger
                .error(format!("health 失败 code={}", grain.code.as_str()));
            http_error(StatusCode::INTERNAL_SERVER_ERROR, &grain).into_response()
        }
    }
}

/// App-level `/mcp` guard: bearer auth, shutdown gate and protocol version gate.
///
/// The bearer check comes first by contract: every `/mcp` request MUST verify
/// the token and a missing/invalid token SHALL return 401 (`mcp-interface` spec
/// R5), so an unauthenticated request gets 401 even while the daemon is
/// stopping. The `503 E_BUSY` shutdown gate (§4.3 step 1) therefore only
/// applies to authenticated requests.
async fn guard(State(state): State<Arc<DaemonState>>, request: Request, next: Next) -> Response {
    if request.uri().path() == "/mcp" {
        let shutting_down = state.shutting_down.load(Ordering::SeqCst);
        if let Err(reject) = check_mcp_request(
            &state.tokens,
            shutting_down,
            request.method(),
            request.headers(),
        ) {
            match &reject {
                McpGuardReject::Unauthorized => state
                    .logger
                    .warn("拒绝未授权的 /mcp 请求（Bearer 缺失或错误）"),
                McpGuardReject::ShuttingDown(_) => state
                    .logger
                    .info("daemon 正在停止，已鉴权 MCP 请求返回 503"),
                McpGuardReject::UnsupportedVersion { version, .. } => state.logger.warn(format!(
                    "拒绝旧协议请求 version={version}（仅支持 {PROTOCOL_VERSION}）"
                )),
            }
            return reject.into_response();
        }
    }
    next.run(request).await
}

/// A `/mcp` request rejected before rmcp dispatch.
#[derive(Debug)]
enum McpGuardReject {
    /// Missing or invalid bearer token (`401 E_AUTH`).
    Unauthorized,
    /// Authenticated request while the daemon is stopping (`503 E_BUSY`).
    ShuttingDown(GrainError),
    /// Pre-2026-07-28 `MCP-Protocol-Version` header (`400 -32022`).
    UnsupportedVersion { version: String, error: GrainError },
}

impl McpGuardReject {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthorized => unauthorized_response(),
            Self::ShuttingDown(error) => http_error(StatusCode::SERVICE_UNAVAILABLE, &error),
            Self::UnsupportedVersion { error, .. } => version_error_response(&error),
        }
    }
}

/// Ordered `/mcp` pre-dispatch gate (unit-testable without a daemon state).
///
/// Contract order: bearer verification first (missing/invalid => 401 and no
/// tool executes), then the shutdown gate for authenticated callers, then the
/// protocol version gate on POST dispatches.
fn check_mcp_request(
    tokens: &TokenManager,
    shutting_down: bool,
    method: &Method,
    headers: &HeaderMap,
) -> std::result::Result<(), McpGuardReject> {
    if !bearer_authorized(tokens, headers) {
        return Err(McpGuardReject::Unauthorized);
    }
    if shutting_down {
        let error =
            GrainError::busy("daemon 正在停止，暂不接受新的 MCP 请求").with_reason("shutting_down");
        return Err(McpGuardReject::ShuttingDown(error));
    }
    if *method == Method::POST {
        if let Some(version) = headers
            .get("mcp-protocol-version")
            .and_then(|value| value.to_str().ok())
        {
            if version != PROTOCOL_VERSION {
                let error = GrainError::unsupported(format!(
                    "不支持的 MCP 协议版本：{version}；本服务仅支持 {PROTOCOL_VERSION}，请升级客户端"
                ));
                return Err(McpGuardReject::UnsupportedVersion {
                    version: version.to_string(),
                    error,
                });
            }
        }
        // A missing header is rejected by rmcp with 400 (-32020) because
        // `stateless_protocol_metadata_required` is enabled.
    }
    Ok(())
}

fn bearer_authorized(tokens: &TokenManager, headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(header::AUTHORIZATION) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let Some((scheme, token)) = value.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    tokens.verify(token.trim())
}

fn unauthorized_response() -> Response {
    let error = GrainError::auth(
        "缺少或错误的 Bearer token；请重新读取 .grain/token 或运行 grain mcp rotate-token",
    );
    let body = error.to_json();
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(body),
    )
        .into_response()
}

/// `400 -32022` for pre-2026-07-28 clients (never served as a legacy session).
fn version_error_response(error: &GrainError) -> Response {
    let body = json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {
            "code": -32022,
            "message": format!("错误 [{}]: {}", error.code.as_str(), error.message),
            "data": error.to_json()
        }
    });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

fn http_error(status: StatusCode, error: &GrainError) -> Response {
    let body = json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {
            "code": match error.code {
                grain_core::error::ErrorCode::Auth => -32001,
                grain_core::error::ErrorCode::Busy => -32000,
                _ => -32000,
            },
            "message": format!("错误 [{}]: {}", error.code.as_str(), error.message),
            "data": error.to_json()
        }
    });
    (status, Json(body)).into_response()
}

/// Bind the loopback HTTP listener. Port occupancy is a fatal, actionable error
/// (the port is never auto-incremented, §7.3).
pub(crate) async fn bind(port: u16) -> Result<tokio::net::TcpListener, GrainError> {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    tokio::net::TcpListener::bind(address).await.map_err(|error| {
        GrainError::io_reason(
            "port_in_use",
            format!(
                "无法监听 HTTP 127.0.0.1:{port}：{error}；端口被占用时请停止占用进程，或用 grain daemon set-port <新端口> 修改 daemon.port（Grain 不会自动递增端口）"
            ),
        )
    })
}

/// Serve the router until graceful shutdown is requested.
pub(crate) async fn serve(
    listener: tokio::net::TcpListener,
    state: Arc<DaemonState>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let app = router(state.clone());
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = shutdown.wait_for(|value| *value).await;
    });
    if let Err(error) = server.await {
        state
            .logger
            .error(format!("HTTP 服务异常退出: {error}（不记录请求体）"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grain_core::constants::VERSION;
    use grain_core::layout::DataDir;
    use grain_core::types::{Health, HealthState};

    /// Real token manager on a temporary data directory (no daemon needed).
    fn test_tokens() -> (tempfile::TempDir, TokenManager) {
        let dir = tempfile::tempdir().expect("temp dir");
        let data = DataDir::resolve_with(Some(dir.path()), None, None).expect("data dir");
        data.ensure_runtime().expect("runtime dirs");
        (
            dir,
            TokenManager::load_or_create(&data).expect("token manager"),
        )
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}")
                .parse()
                .expect("valid header value"),
        );
        headers
    }

    #[test]
    fn unauthorized_response_is_401_with_www_authenticate() {
        let response = unauthorized_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Bearer"
        );
    }

    #[test]
    fn version_gate_returns_400_and_unsupported_payload() {
        let error = GrainError::unsupported("不支持的 MCP 协议版本：2025-11-25");
        let response = version_error_response(&error);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn health_type_is_serializable_without_secret_fields() {
        let health = Health {
            version: VERSION.to_string(),
            protocol_version: PROTOCOL_VERSION.to_string(),
            ready: true,
            index_ready: true,
            state: HealthState::Ready,
            host: "localhost".into(),
        };
        let value = serde_json::to_value(&health).unwrap();
        assert_eq!(value["protocolVersion"], "2026-07-28");
        for forbidden in ["token", "pid", "path"] {
            assert!(value.get(forbidden).is_none(), "{forbidden}");
        }
    }

    #[test]
    fn stopping_mcp_rejects_missing_and_invalid_tokens_with_401() {
        let (_dir, tokens) = test_tokens();
        for headers in [HeaderMap::new(), bearer_headers("not-the-token")] {
            let reject = check_mcp_request(&tokens, true, &Method::POST, &headers)
                .expect_err("unauthenticated request must be rejected");
            let response = reject.into_response();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
                "Bearer"
            );
        }
    }

    #[test]
    fn stopping_mcp_returns_503_for_authenticated_request() {
        let (_dir, tokens) = test_tokens();
        let headers = bearer_headers(tokens.current().as_str());
        let reject = check_mcp_request(&tokens, true, &Method::POST, &headers)
            .expect_err("stopping daemon must reject new tool calls");
        let response = reject.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().get(header::WWW_AUTHENTICATE).is_none());
    }

    #[test]
    fn version_gate_runs_after_auth_when_not_stopping() {
        let (_dir, tokens) = test_tokens();
        let mut headers = bearer_headers(tokens.current().as_str());
        headers.insert("mcp-protocol-version", "2025-11-25".parse().unwrap());
        let reject = check_mcp_request(&tokens, false, &Method::POST, &headers)
            .expect_err("old protocol version must be rejected");
        assert_eq!(reject.into_response().status(), StatusCode::BAD_REQUEST);

        headers.insert("mcp-protocol-version", PROTOCOL_VERSION.parse().unwrap());
        assert!(check_mcp_request(&tokens, false, &Method::POST, &headers).is_ok());

        // The shutdown gate still wins over the version gate for authenticated
        // requests, and never over the auth gate for unauthenticated ones.
        let reject = check_mcp_request(&tokens, true, &Method::POST, &headers)
            .expect_err("stopping daemon must reject authenticated requests");
        assert_eq!(
            reject.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn bearer_authorized_accepts_case_insensitive_scheme_and_rejects_others() {
        let (_dir, tokens) = test_tokens();
        let token = tokens.current().to_string();
        for scheme in ["Bearer", "bearer", "BEARER"] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                format!("{scheme} {token}").parse().unwrap(),
            );
            assert!(bearer_authorized(&tokens, &headers), "{scheme}");
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Basic {token}").parse().unwrap(),
        );
        assert!(!bearer_authorized(&tokens, &headers));
        // Missing header, unsplittable header and wrong token are all rejected.
        assert!(!bearer_authorized(&tokens, &HeaderMap::new()));
        headers.insert(header::AUTHORIZATION, "Bearer".parse().unwrap());
        assert!(!bearer_authorized(&tokens, &headers));
        let headers = bearer_headers("not-the-token");
        assert!(!bearer_authorized(&tokens, &headers));
    }
}
