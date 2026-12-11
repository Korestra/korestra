// SPDX-License-Identifier: Apache-2.0
//! The page follows a thinking chat over Server-Sent Events, with the text
//! streamed from the model.
//!
//! The project's model is set as its Settings page keeps it. The
//! OpenAI-compatible endpoint is a loopback replay that answers with an SSE
//! stream, as a streaming endpoint does.

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-model/tests/support/fake_http.rs"]
mod fake_http;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/stored_settings.rs"]
mod stored;
use chat_fixture::*;
use fake_http::FakeHttp;

#[tokio::test]
async fn a_thinking_chat_streams_its_text_to_the_page() {
    let f = fixture().await;
    let server = FakeHttp::start(|r| match r.path.as_str() {
        "/v1/models" => (
            200,
            json!({"object": "list", "data": [{"id": "model-s"}]}).to_string(),
        ),
        "/v1/chat/completions" => (
            200,
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"The person greets; \"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"answer briefly.\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\" there.\"}}]}\n\n\
             data: [DONE]\n\n"
                .to_string(),
        ),
        _ => (404, "{}".into()),
    })
    .await;
    let base = format!("{}/v1", server.base);
    stored::save_for_project(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
        &[
            ("LLM_BASE_URL", Some(base.as_str())),
            ("LLM_API_KEY", Some("test-key-never-shown")),
            ("LLM_MODEL", Some("model-s")),
        ],
    )
    .await;

    let (status, created) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/chats", f.project),
        Some(json!({"message": "Hi"})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{created}");
    let id = created["session"]["id"].as_str().unwrap().to_string();

    let resp = korestra_api::router(f.state.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/projects/{}/chats/{id}/events", f.project))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    assert_eq!(
        resp.headers()["content-type"].to_str().unwrap(),
        "text/event-stream"
    );
    let body = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("event: done"), "{body}");
    assert!(
        body.contains("Hello") && body.contains(" there."),
        "the text reaches the page as it streams: {body}"
    );
    assert!(!body.contains("test-key-never-shown"));
    // What the model thinks reaches the page too, as its own events.
    assert!(body.contains("event: thinking"), "{body}");
    assert!(
        body.contains("The person greets; ") && body.contains("answer briefly."),
        "{body}"
    );

    let (_, opened) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/chats/{id}", f.project),
        None,
    )
    .await;
    assert_eq!(opened["pending"], false, "{opened}");
    assert_eq!(
        opened["messages"][1]["reply"]["sections"][0]["text"],
        "Hello there."
    );
    assert_eq!(opened["messages"][1]["reply"]["mode"], "model");
    // …and stays with the reply, for the Thinking panel.
    assert_eq!(
        opened["messages"][1]["reply"]["thinking"],
        "The person greets; answer briefly."
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
