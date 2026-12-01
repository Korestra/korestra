// SPDX-License-Identifier: Apache-2.0
//! Live-slice tests: OpenAI-compatible provider adapter.
//!
//! HTTP behavior is driven against a REAL local TCP server (loopback std
//! TcpListener) serving deterministic OpenAI-style JSON — a replay fixture
//! at the transport boundary, not a mock of our own domain logic. The
//! separately-gated live call against the owner-provided endpoint is in
//! `live_eval.rs` (ignored by default; runs only with LLM_* env present).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::Provider;

/// Serve one canned response then capture the request body.
fn spawn_fixture(
    status_line: &'static str,
    body: &'static str,
) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap().to_string();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0u8; 65536];
        let mut raw = Vec::new();
        loop {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                // Read until body complete (Content-Length parse below); for
                // fixture simplicity, one read after headers is enough here.
                break;
            }
        }
        let request = String::from_utf8_lossy(&raw).to_string();
        let response = format!("HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        stream.write_all(response.as_bytes()).ok();
        stream.flush().ok();
        request
    });
    (addr, handle)
}

fn ok_body() -> &'static str {
    r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"fixture-model","choices":[{"index":0,"message":{"role":"assistant","content":"{\"schema_version\":\"claim-extraction-v1\",\"claims\":[],\"relationships\":[],\"needs_context\":[]}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#
}

fn config(addr: &str) -> OpenAiCompatConfig {
    OpenAiCompatConfig {
        base_url: format!("http://{addr}/v1"),
        api_key: "test-key".to_string(),
        model: "fixture-model".to_string(),
        timeout: std::time::Duration::from_secs(5),
    }
}

#[tokio::test]
async fn sends_chat_completions_request_with_auth_and_model() {
    let (addr, server) = spawn_fixture("200 OK", ok_body());
    let provider = OpenAiCompatProvider::new(config(&addr));
    let resp = provider
        .complete("PROMPT TEXT".to_string())
        .await
        .expect("ok");
    let request = server.join().unwrap();
    assert!(
        request.contains("POST /v1/chat/completions"),
        "path: {request}"
    );
    assert!(
        request.contains("authorization: Bearer test-key")
            || request.contains("Authorization: Bearer test-key"),
        "auth header"
    );
    assert!(request.contains("fixture-model"), "model in body");
    assert!(request.contains("PROMPT TEXT"), "prompt in body");
    assert!(!resp.text.is_empty());
    assert_eq!(resp.text, "{\"schema_version\":\"claim-extraction-v1\",\"claims\":[],\"relationships\":[],\"needs_context\":[]}");
    // Cost accounting: usage tokens must be surfaced.
    assert_eq!(resp.total_tokens, Some(15));
}

#[tokio::test]
async fn rate_limit_maps_to_provider_failure_for_retry() {
    let body = r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#;
    let (addr, _server) = spawn_fixture("429 Too Many Requests", body);
    let provider = OpenAiCompatProvider::new(config(&addr));
    let err = provider.complete("p".into()).await;
    // Named for what it is: still retryable, not disguised as a timeout.
    assert!(
        matches!(&err, Err(f @ korestra_model::ProviderFailure::RateLimited(_)) if f.retryable()),
        "429 must map to a retryable rate-limit failure, got {err:?}"
    );
}

#[tokio::test]
async fn server_error_maps_to_provider_failure() {
    let (addr, _server) = spawn_fixture("500 Internal Server Error", "{\"error\":{}}");
    let provider = OpenAiCompatProvider::new(config(&addr));
    let err = provider.complete("p".into()).await;
    assert!(
        matches!(&err, Err(f @ korestra_model::ProviderFailure::Server(500, _)) if f.retryable()),
        "5xx must map to a retryable server failure, got {err:?}"
    );
}

#[tokio::test]
async fn missing_content_is_a_provider_failure_not_empty_success() {
    let body =
        r#"{"choices":[{"index":0,"message":{"role":"assistant"}}],"usage":{"total_tokens":1}}"#;
    let (addr, _server) = spawn_fixture("200 OK", body);
    let provider = OpenAiCompatProvider::new(config(&addr));
    let err = provider.complete("p".into()).await;
    assert!(err.is_err(), "missing content must not be an empty success");
}

#[tokio::test]
async fn a_conversation_is_sent_as_role_tagged_messages() {
    let (addr, server) = spawn_fixture("200 OK", ok_body());
    let provider = OpenAiCompatProvider::new(config(&addr));
    let msg = |role: &str, content: &str| korestra_model::AgentMessage {
        parts: Vec::new(),
        role: role.into(),
        content: content.into(),
    };
    provider
        .complete_messages(vec![
            msg("system", "RULES"),
            msg("user", "QUESTION"),
            msg("assistant", "STEP"),
        ])
        .await
        .expect("ok");
    let request = server.join().unwrap();
    for part in [
        r#"{"content":"RULES","role":"system"}"#,
        r#"{"content":"QUESTION","role":"user"}"#,
        r#"{"content":"STEP","role":"assistant"}"#,
    ] {
        assert!(request.contains(part), "{part} missing: {request}");
    }
}
