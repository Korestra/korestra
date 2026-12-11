// SPDX-License-Identifier: Apache-2.0
//! The MCP client against a local Streamable-HTTP server that behaves like
//! the official ones do: SSE-framed replies, a session
//! id, JSON-RPC errors for a refused app, 401 without credentials, and a
//! session that can expire.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use korestra_mcp_client::{McpClient, McpEndpoint, McpError};
use serde_json::{json, Value};

#[derive(Clone, Default)]
struct Server {
    inits: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    /// Answer the next tools/call with 404 (session expired).
    expire_next: Arc<std::sync::atomic::AtomicBool>,
    /// Answer the next tools/call as GitHub's server does once its session
    /// is gone: 400 `invalid session`.
    invalid_next: Arc<std::sync::atomic::AtomicBool>,
    /// Refuse like Slack does for an app not enabled for MCP.
    refuse: bool,
    /// Answer this many tools/calls with 502, as GitHub's server did for the
    /// owner.
    fail_502: Arc<AtomicUsize>,
    /// Answer this many tools/calls with a stream that ends before the reply
    /// ("no JSON-RPC reply in the response").
    cut_off: Arc<AtomicUsize>,
    /// Keep this many tools/calls waiting far longer than any client waits.
    hang: Arc<AtomicUsize>,
}

fn take(n: &AtomicUsize) -> bool {
    n.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
        .is_ok()
}

fn sse(body: Value) -> Response {
    (
        [
            ("content-type", "text/event-stream"),
            ("mcp-session-id", "sess-1"),
        ],
        format!("event: message\ndata: {body}\n\n"),
    )
        .into_response()
}

async fn handle(State(s): State<Server>, headers: HeaderMap, Json(req): Json<Value>) -> Response {
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer good-token") {
        return (
            StatusCode::UNAUTHORIZED,
            [(
                "www-authenticate",
                "Bearer resource_metadata=\"https://x/.well-known\"",
            )],
            "",
        )
            .into_response();
    }
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req["method"].as_str().unwrap_or("");
    if s.refuse {
        return Json(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600,
            "message": "App is not enabled for Slack MCP server access. Please enable it here: https://api.slack.com/apps/A1/app-assistant"}}))
        .into_response();
    }
    match method {
        "initialize" => {
            s.inits.fetch_add(1, Ordering::SeqCst);
            sse(json!({"jsonrpc": "2.0", "id": id, "result": {
                "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "1"}}}))
        }
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        _ if headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) != Some("sess-1") => {
            (StatusCode::BAD_REQUEST, "missing session").into_response()
        }
        "tools/list" => sse(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
            {"name": "list_commits", "description": "list", "inputSchema": {"type": "object"},
             "annotations": {"readOnlyHint": true}},
            {"name": "create_branch", "description": "write", "inputSchema": {"type": "object"}}
        ]}})),
        "tools/call" => {
            if s.expire_next.swap(false, Ordering::SeqCst) {
                return StatusCode::NOT_FOUND.into_response();
            }
            if s.invalid_next.swap(false, Ordering::SeqCst) {
                return (StatusCode::BAD_REQUEST, "invalid session\n").into_response();
            }
            s.calls.fetch_add(1, Ordering::SeqCst);
            if take(&s.hang) {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
            if take(&s.fail_502) {
                return (StatusCode::BAD_GATEWAY, "upstream error").into_response();
            }
            if take(&s.cut_off) {
                let progress =
                    json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}});
                return (
                    [("content-type", "text/event-stream")],
                    format!("event: message\ndata: {progress}\n\n"),
                )
                    .into_response();
            }
            // A notification first, as servers may stream progress.
            let progress =
                json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}});
            let result = json!({"jsonrpc": "2.0", "id": id, "result": {"content": [
                {"type": "text", "text": "[{\"sha\":\"abc\"}]"}]}});
            (
                [("content-type", "text/event-stream")],
                format!("event: message\ndata: {progress}\n\nevent: message\ndata: {result}\n\n"),
            )
                .into_response()
        }
        _ => Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "no"}}))
            .into_response(),
    }
}

async fn start(server: Server) -> String {
    let app = Router::new().route("/mcp", post(handle)).with_state(server);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/mcp")
}

fn client(url: &str, token: &str) -> McpClient {
    McpClient::new(
        McpEndpoint::new(url)
            .bearer(token)
            .allow_tools(&["list_commits"]),
    )
    .unwrap()
}

#[tokio::test]
async fn a_tool_is_called_over_a_session_and_its_json_read() {
    let server = Server::default();
    let url = start(server.clone()).await;
    let c = client(&url, "good-token");
    let tools = c.list_tools().await.unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].read_only, Some(true));
    let result = c
        .call_tool("list_commits", json!({"owner": "o"}))
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.json().unwrap()[0]["sha"], "abc");
    assert_eq!(
        server.inits.load(Ordering::SeqCst),
        1,
        "one session for both"
    );
}

#[tokio::test]
async fn a_tool_outside_the_allow_list_is_refused_before_any_request() {
    let server = Server::default();
    let url = start(server.clone()).await;
    let c = client(&url, "good-token");
    let err = c.call_tool("create_branch", json!({})).await.unwrap_err();
    assert!(matches!(err, McpError::NotAllowed(_)), "{err:?}");
    assert_eq!(server.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_expired_session_is_opened_again_once() {
    let server = Server::default();
    let url = start(server.clone()).await;
    let c = client(&url, "good-token");
    c.call_tool("list_commits", json!({})).await.unwrap();
    server.expire_next.store(true, Ordering::SeqCst);
    c.call_tool("list_commits", json!({})).await.unwrap();
    assert_eq!(server.inits.load(Ordering::SeqCst), 2);
}

/// Seen again and again: "github: protocol: HTTP 400: invalid session ; asked
/// the API instead". GitHub's server answers 400, not 404,
/// once a session is gone; the dead session was kept, so every later call
/// failed. It is opened again, as for a 404.
#[tokio::test]
async fn a_400_invalid_session_opens_a_new_session_once() {
    let server = Server::default();
    let url = start(server.clone()).await;
    let c = client(&url, "good-token");
    c.call_tool("list_commits", json!({})).await.unwrap();
    server.invalid_next.store(true, Ordering::SeqCst);
    let r = c.call_tool("list_commits", json!({})).await.unwrap();
    assert_eq!(r.json().unwrap()[0]["sha"], "abc");
    assert_eq!(server.inits.load(Ordering::SeqCst), 2, "one new session");
}

#[tokio::test]
async fn a_refusal_is_reported_as_one_with_the_providers_words() {
    let url = start(Server {
        refuse: true,
        ..Default::default()
    })
    .await;
    let err = client(&url, "good-token").list_tools().await.unwrap_err();
    match err {
        McpError::Refused(m) => assert!(m.contains("not enabled for Slack MCP"), "{m}"),
        other => panic!("{other:?}"),
    }
    let url = start(Server::default()).await;
    let err = client(&url, "bad-token").list_tools().await.unwrap_err();
    assert!(matches!(err, McpError::Refused(_)), "{err:?}");
}

/// Seen many times: "github: transport: official server error 502; asked
/// the API instead" and "github: protocol: no JSON-RPC reply in the response;
/// asked the API instead". The server answers the same call a
/// moment later; a read is safe to ask again, so one blip is asked again once
/// instead of falling back — and a cut-off answer is a transient failure, not
/// a protocol error.
#[tokio::test]
async fn a_502_or_a_cut_off_answer_is_asked_again_once() {
    let server = Server::default();
    let url = start(server.clone()).await;
    let c = client(&url, "good-token");
    server.fail_502.store(1, Ordering::SeqCst);
    let r = c.call_tool("list_commits", json!({})).await.unwrap();
    assert_eq!(r.json().unwrap()[0]["sha"], "abc");
    server.cut_off.store(1, Ordering::SeqCst);
    let r = c.call_tool("list_commits", json!({})).await.unwrap();
    assert_eq!(r.json().unwrap()[0]["sha"], "abc");
    assert_eq!(
        server.calls.load(Ordering::SeqCst),
        4,
        "each blip asked once more"
    );

    server.cut_off.store(2, Ordering::SeqCst);
    let err = c.call_tool("list_commits", json!({})).await.unwrap_err();
    assert!(matches!(err, McpError::Transport(_)), "{err:?}");
    server.fail_502.store(2, Ordering::SeqCst);
    let err = c.call_tool("list_commits", json!({})).await.unwrap_err();
    assert!(matches!(err, McpError::Transport(_)), "{err:?}");
}

/// "could not reach the MCP server: error sending request" said nothing
/// about why; the underlying cause is named (never the URL).
#[tokio::test]
async fn an_unreachable_server_is_named_with_its_cause() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let err = client(&format!("http://{addr}/mcp"), "good-token")
        .list_tools()
        .await
        .unwrap_err();
    let said = err.to_string();
    assert!(matches!(err, McpError::Transport(_)), "{said}");
    assert!(said.contains("could not reach the MCP server"), "{said}");
    assert!(said.contains('('), "a cause is named: {said}");
    assert!(!said.contains("127.0.0.1"), "no URL: {said}");
}

/// A server that does not answer is given up on after the endpoint's own
/// time, once — never asked again with the same wait — and the error says
/// it was a timeout, so the caller can stop asking that server for a while.
#[tokio::test]
async fn a_server_that_does_not_answer_is_a_timeout_after_the_endpoints_time_not_asked_again() {
    let server = Server::default();
    let url = start(server.clone()).await;
    let c = McpClient::new(
        McpEndpoint::new(&url)
            .bearer("good-token")
            .allow_tools(&["list_commits"])
            .timeout(std::time::Duration::from_secs(1)),
    )
    .unwrap();
    c.list_tools().await.unwrap();
    server.hang.store(1, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let err = c.call_tool("list_commits", json!({})).await.unwrap_err();
    assert!(matches!(err, McpError::Timeout(1)), "{err:?}");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(2_500),
        "given up after about a second, not retried: {:?}",
        started.elapsed()
    );
    assert_eq!(server.calls.load(Ordering::SeqCst), 1, "asked once");
}
