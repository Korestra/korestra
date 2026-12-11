// SPDX-License-Identifier: Apache-2.0
//! Servers the owner connects:
//! a local command speaking newline-delimited JSON-RPC on stdin/stdout, a
//! remote server over the 2024 HTTP+SSE transport, and a Streamable HTTP
//! server whose every tool may be called.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use korestra_mcp_client::{Connection, McpEndpoint, ServerSpec, StdioSpec};
use serde_json::{json, Value};

fn fake_stdio() -> StdioSpec {
    StdioSpec {
        command: "python3".into(),
        args: vec![format!(
            "{}/tests/support/fake_stdio_server.py",
            env!("CARGO_MANIFEST_DIR")
        )],
        env: vec![("FAKE_KEY".into(), "fake-secret-123".into())],
        cwd: None,
        timeout: Duration::from_secs(20),
        before_exec: None,
    }
}

#[tokio::test]
async fn a_command_server_lists_and_calls_its_tools_and_answers_its_own_ping() {
    // Something Korestra's own process holds, as the shell's exported `.env` is.
    std::env::set_var("KORESTRA_TEST_PARENT_SECRET", "parent-only");
    let conn = Connection::open(ServerSpec::Stdio(fake_stdio()))
        .await
        .unwrap();
    let tools = conn.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["echo", "add_note", "env", "fail", "crash"]);
    assert_eq!(tools[0].read_only, Some(true));
    assert_eq!(tools[1].read_only, None, "not marked: may change things");

    let r = conn.call_tool("echo", json!({"text": "hi"})).await.unwrap();
    assert!(!r.is_error);
    assert_eq!(r.text(), "echo: hi");
    // Every tool may be called, not only read-only ones.
    let r = conn
        .call_tool("add_note", json!({"note": "n"}))
        .await
        .unwrap();
    assert_eq!(r.text(), "noted: n");
    let r = conn.call_tool("fail", json!({})).await.unwrap();
    assert!(
        r.is_error,
        "an error result is the server's answer, not a failure"
    );

    let seen = conn
        .call_tool("env", json!({}))
        .await
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        seen["ping_answered"], true,
        "the server's own ping was answered"
    );
    assert_eq!(seen["FAKE_KEY_VALUE_OK"], true, "its own env is passed");
    assert_eq!(seen["PATH"], true);
    assert_eq!(
        seen["GITHUB_TOKEN"],
        false,
        "{product_name}'s credentials never reach a server",
        product_name = korestra_domain::PRODUCT
    );
    assert_eq!(seen["LLM_API_KEY"], false);
    assert_eq!(
        seen["KORESTRA_TEST_PARENT_SECRET"],
        false,
        "nothing of {product_name}'s environment but PATH, HOME and the like",
        product_name = korestra_domain::PRODUCT
    );
}

#[tokio::test]
async fn a_command_server_that_exits_is_named_with_what_it_said() {
    let conn = Connection::open(ServerSpec::Stdio(fake_stdio()))
        .await
        .unwrap();
    let err = conn.call_tool("crash", json!({})).await.unwrap_err();
    let said = err.to_string();
    assert!(said.contains("crashing on request"), "{said}");
    assert!(!conn.alive());
    let err = conn
        .call_tool("echo", json!({"text": "x"}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not running"), "{err}");
}

#[tokio::test]
async fn a_command_that_does_not_exist_is_said_plainly() {
    let mut spec = fake_stdio();
    spec.command = "korestra-no-such-command-xyz".into();
    let err = Connection::open(ServerSpec::Stdio(spec))
        .await
        .expect_err("no such command");
    assert!(
        err.to_string().contains("korestra-no-such-command-xyz"),
        "{err}"
    );
}

// ------------------------------------------------ the 2024 HTTP+SSE transport

#[derive(Clone, Default)]
struct SseServer {
    tx: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Value>>>>,
    auth_seen: Arc<Mutex<Vec<String>>>,
}

async fn sse_stream(
    State(s): State<SseServer>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    s.auth_seen.lock().unwrap().push(
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string(),
    );
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    *s.tx.lock().unwrap() = Some(tx);
    let first = Event::default()
        .event("endpoint")
        .data("/messages?sessionId=abc");
    let rest = futures_util::stream::unfold(rx, |mut rx| async move {
        let v = rx.recv().await?;
        Some((
            Ok::<_, std::convert::Infallible>(
                Event::default().event("message").data(v.to_string()),
            ),
            rx,
        ))
    });
    use futures_util::StreamExt;
    Sse::new(futures_util::stream::once(async move { Ok(first) }).chain(rest))
}

async fn sse_message(
    State(s): State<SseServer>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    Json(msg): Json<Value>,
) -> StatusCode {
    if q.get("sessionId").map(String::as_str) != Some("abc") {
        return StatusCode::NOT_FOUND;
    }
    let Some(tx) = s.tx.lock().unwrap().clone() else {
        return StatusCode::BAD_REQUEST;
    };
    let id = msg["id"].clone();
    let reply = match msg["method"].as_str().unwrap_or("") {
        "initialize" => Some(json!({"jsonrpc": "2.0", "id": id, "result": {
            "protocolVersion": "2024-11-05", "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake-sse", "version": "1"}}})),
        "tools/list" => Some(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
            {"name": "search", "description": "Search the web.",
             "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}}}]}})),
        "tools/call" => Some(json!({"jsonrpc": "2.0", "id": id, "result": {"content": [
            {"type": "text", "text": format!("results for {}", msg["params"]["arguments"]["q"].as_str().unwrap_or(""))}]}})),
        _ => None,
    };
    if let Some(r) = reply {
        let _ = tx.send(r);
    }
    StatusCode::ACCEPTED
}

#[tokio::test]
async fn a_server_on_the_sse_transport_answers_over_its_stream() {
    let server = SseServer::default();
    let app = Router::new()
        .route("/sse", get(sse_stream))
        .route("/messages", post(sse_message))
        .with_state(server.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let conn = Connection::open(ServerSpec::Sse(
        McpEndpoint::new(&format!("http://{addr}/sse"))
            .bearer("sse-token")
            .allow_any_tool(),
    ))
    .await
    .unwrap();
    let tools = conn.list_tools().await.unwrap();
    assert_eq!(tools[0].name, "search");
    let r = conn
        .call_tool("search", json!({"q": "rust"}))
        .await
        .unwrap();
    assert_eq!(r.text(), "results for rust");
    assert!(server
        .auth_seen
        .lock()
        .unwrap()
        .iter()
        .all(|a| a == "Bearer sse-token"));
}
