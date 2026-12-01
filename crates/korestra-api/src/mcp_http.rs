// SPDX-License-Identifier: Apache-2.0
//! Streamable HTTP MCP endpoint (`/mcp`) served directly by Korestra.
//!
//! - Unauthenticated requests return `401 Unauthorized` with an RFC 9728
//!   `WWW-Authenticate: Bearer resource_metadata="...", scope="mcp"` header so
//!   MCP clients automatically discover the OAuth 2.1 flow.
//! - Authenticated `POST /mcp` requests execute MCP JSON-RPC 2.0 calls via
//!   `korestra_mcp::McpServer` backed by an in-process Axum router transport,
//!   reusing the exact same authorization, source scope, and credential
//!   resolution as every REST route.

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{ALLOW, CONTENT_TYPE, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use korestra_domain::RequestContext;
use korestra_mcp::{ApiTransportError, KorestraProvider, KorestraTransport, McpServer, RpcRequest};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::caller::{Caller, CallerPrincipal};
use crate::platform::{external_origin, header, require_org, P};
use crate::AppState;

/// In-process [`KorestraTransport`] dispatching directly through an Axum router
/// with an already-verified caller identity (shared mode) or local session.
struct RouterTransport {
    router: Router,
    caller: Option<Caller>,
    host: String,
    session_header: Option<String>,
}

impl RouterTransport {
    async fn call_router(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ApiTransportError> {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("host", &self.host)
            .header("accept", "application/json");
        if let Some(sess) = &self.session_header {
            builder = builder.header("x-korestra-session", sess);
        }
        let req_body = match body {
            Some(v) => {
                builder = builder.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let mut req = builder
            .body(req_body)
            .map_err(|e| ApiTransportError::Transport(format!("build request: {e}")))?;
        if let Some(caller) = &self.caller {
            req.extensions_mut().insert(caller.clone());
        }
        let resp = self
            .router
            .clone()
            .oneshot(req)
            .await
            .map_err(|e| ApiTransportError::Transport(format!("dispatch: {e}")))?;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
            .await
            .map_err(|e| ApiTransportError::Transport(format!("read response: {e}")))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        if !status.is_success() {
            return Err(ApiTransportError::Http {
                status: status.as_u16(),
                body: value,
            });
        }
        Ok(value)
    }
}

#[async_trait]
impl KorestraTransport for RouterTransport {
    async fn get_json(&self, path_and_query: &str) -> Result<Value, ApiTransportError> {
        self.call_router(Method::GET, path_and_query, None).await
    }

    async fn post_json(&self, path: &str, body: &Value) -> Result<Value, ApiTransportError> {
        self.call_router(Method::POST, path, Some(body)).await
    }
}

fn unauthorized_with_challenge(origin: &str) -> Response {
    let challenge = format!(
        "Bearer resource_metadata=\"{origin}/.well-known/oauth-protected-resource\", scope=\"mcp\""
    );
    let mut resp = (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": "unauthenticated",
            "detail": "Bearer access token required; discover OAuth endpoints via resource_metadata",
        })),
    )
        .into_response();
    if let Ok(val) = HeaderValue::from_str(&challenge) {
        resp.headers_mut().insert(WWW_AUTHENTICATE, val);
    }
    resp
}

async fn handle_rpc(transport: RouterTransport, body: axum::body::Bytes) -> Response {
    let request: RpcRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            let err = korestra_mcp::RpcResponse::err(
                Value::Null,
                korestra_mcp::RpcError::new(
                    korestra_mcp::protocol::CODE_PARSE_ERROR,
                    format!("parse error: {e}"),
                ),
            );
            return (
                StatusCode::OK,
                [(CONTENT_TYPE, "application/json")],
                Json(err),
            )
                .into_response();
        }
    };
    let server = McpServer::new(KorestraProvider::new(transport));
    match server.handle_request(request).await {
        Some(resp) => (
            StatusCode::OK,
            [(CONTENT_TYPE, "application/json")],
            Json(resp),
        )
            .into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn mcp_get_unsupported() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(ALLOW, "POST, DELETE")],
        Json(json!({
            "error": "method_not_allowed",
            "detail": "this MCP endpoint accepts JSON-RPC over POST /mcp"
        })),
    )
        .into_response()
}

async fn mcp_delete_session() -> StatusCode {
    StatusCode::NO_CONTENT
}

// ---------------------------------------------------------------------------
// Shared mode
// ---------------------------------------------------------------------------

async fn shared_mcp_post(
    State(p): State<P>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let origin = {
        let o = external_origin(&p.public_base(), &headers);
        if o.is_empty() {
            header(&headers, "host")
                .map(|h| format!("http://{h}"))
                .unwrap_or_else(|| "http://127.0.0.1:8787".into())
        } else {
            o
        }
    };
    // `/mcp` authenticates strictly via `Authorization: Bearer <token>` (never
    // via browser cookies), so cross-origin MCP clients cannot trigger
    // ambient-cookie CSRF.
    let Some(bearer) = header(&headers, "authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return unauthorized_with_challenge(&origin);
    };
    let mut bearer_headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&format!("Bearer {bearer}")) {
        bearer_headers.insert(axum::http::header::AUTHORIZATION, v);
    }
    let in_org = match require_org(&p, &bearer_headers).await {
        Ok(o) => o,
        Err((StatusCode::UNAUTHORIZED, _)) => return unauthorized_with_challenge(&origin),
        Err(e) => return e.into_response(),
    };
    let caller = Caller {
        context: RequestContext::new(in_org.member.tenant_id, in_org.member.principal_id),
        principal: CallerPrincipal::Human(Box::new(in_org.member)),
    };
    let host = header(&headers, "host").unwrap_or("127.0.0.1").to_string();
    let transport = RouterTransport {
        router: in_org.rt.router.clone(),
        caller: Some(caller),
        host,
        session_header: None,
    };
    handle_rpc(transport, body).await
}

pub fn shared_routes(_platform: P) -> Router<P> {
    Router::new().route(
        "/mcp",
        post(shared_mcp_post)
            .get(mcp_get_unsupported)
            .delete(mcp_delete_session)
            .options(|| async { StatusCode::NO_CONTENT }),
    )
}

// ---------------------------------------------------------------------------
// Local mode
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct LocalMcpState {
    state: AppState,
    inner_app: Router,
}

async fn local_mcp_post(
    State(local): State<LocalMcpState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let host = header(&headers, "host")
        .unwrap_or("127.0.0.1:8787")
        .to_string();
    let origin = format!("http://{host}");

    let bearer = header(&headers, "authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty());

    let valid = match bearer {
        Some(tok) if tok.starts_with(crate::mcp_oauth::ACCESS_TOKEN_PREFIX) => {
            match local.state.pg.as_ref() {
                Some(pool) => crate::mcp_oauth::validate_local_access_token(
                    pool,
                    *local.state.local_context.tenant_id.as_uuid(),
                    tok,
                )
                .await
                .unwrap_or(false),
                None => false,
            }
        }
        Some(tok) => local.state.sessions.is_valid_session(tok),
        None => false,
    };
    if !valid {
        return unauthorized_with_challenge(&origin);
    }

    let transport = RouterTransport {
        router: local.inner_app.clone(),
        caller: None,
        host,
        session_header: None,
    };
    handle_rpc(transport, body).await
}

pub fn local_routes(state: AppState, inner_app: Router) -> Router {
    Router::new()
        .route(
            "/mcp",
            post(local_mcp_post)
                .get(mcp_get_unsupported)
                .delete(mcp_delete_session)
                .options(|| async { StatusCode::NO_CONTENT }),
        )
        .with_state(LocalMcpState { state, inner_app })
}
