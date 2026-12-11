// SPDX-License-Identifier: Apache-2.0
//! The chat model is chosen in the chat screen.
//!
//! The project's model is set as its Settings page keeps it. The
//! OpenAI-compatible endpoint is a loopback replay that records requests.

use serde_json::{json, Value};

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
async fn the_chat_screen_lists_models_and_a_message_can_pick_one_and_its_effort() {
    let f = fixture().await; // clears LLM_* for a clean start
    let server = FakeHttp::start(|r| match r.path.as_str() {
        "/v1/models" => (
            200,
            json!({"object": "list", "data": [
                {"id": "model-a", "label": "Model A", "context_length": 64000},
                {"id": "model-b", "label": "Model B", "context_length": 128000},
                {"id": "model-c"}
            ]})
            .to_string(),
        ),
        "/v1/chat/completions" => (
            200,
            json!({"choices": [{"message": {"role": "assistant", "content":
                json!({"type": "answer", "abstained": false, "uncertainty": [], "followup_questions": [],
                       "sections": [{"text": "Hello from the picked model.", "citation_ids": []}]}).to_string()
            }}]})
            .to_string(),
        ),
        _ => (404, "{}".into()),
    })
    .await;
    let base = format!("{}/v1", server.base);
    let (pool, tenant, project) = (
        f.pg.pool.clone(),
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
    );
    stored::save_for_project(
        &pool,
        tenant,
        project,
        &[
            ("LLM_BASE_URL", Some(base.as_str())),
            ("LLM_API_KEY", Some("test-key-never-shown")),
            ("LLM_MODEL", Some("model-a")),
            ("LLM_CHAT_MODEL", Some("model-a")),
            ("LLM_CHAT_REASONING_EFFORT", Some("medium")),
        ],
    )
    .await;
    let models = format!("/api/v1/models?project={}", f.project);

    // The list, with labels, context windows, efforts and the defaults.
    let (status, list) = call(&f.state, "GET", &models, None).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{list}");
    assert_eq!(list["default_model"], "model-a");
    assert_eq!(list["default_effort"], "medium");
    assert_eq!(list["provider"], "openai");
    let ids: Vec<&str> = list["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["model-a", "model-b", "model-c"]);
    assert_eq!(list["models"][1]["context_tokens"], 128000);
    assert!(list["models"][0]["efforts"]
        .as_array()
        .unwrap()
        .contains(&json!("high")));
    assert!(
        !list.to_string().contains("test-key-never-shown"),
        "the key never leaves"
    );

    // A message picks model B at high effort.
    let uri = format!("/api/v1/projects/{}/chat", f.project);
    let (status, reply) = call(
        &f.state,
        "POST",
        &uri,
        Some(json!({"message": "Hi", "model": "model-b", "effort": "high"})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{reply}");
    assert_eq!(reply["model"], "model-b", "{reply}");
    assert_eq!(reply["effort"], "high", "{reply}");
    let sent: Vec<Value> = server
        .seen()
        .iter()
        .filter(|r| r.path == "/v1/chat/completions")
        .map(|r| r.json())
        .collect();
    assert_eq!(sent.last().unwrap()["model"], "model-b");
    assert_eq!(sent.last().unwrap()["reasoning_effort"], "high");

    // Without a choice: the configured model and effort.
    let (_, reply) = call(&f.state, "POST", &uri, Some(json!({"message": "Hi again"}))).await;
    assert_eq!(reply["model"], "model-a", "{reply}");
    let last = server
        .seen()
        .into_iter()
        .rev()
        .find(|r| r.path == "/v1/chat/completions")
        .unwrap()
        .json();
    assert_eq!(last["model"], "model-a");
    assert_eq!(last["reasoning_effort"], "medium");

    // A model the endpoint does not offer is refused, not tried.
    let before = server.seen().len();
    let (status, body) = call(
        &f.state,
        "POST",
        &uri,
        Some(json!({"message": "Hi", "model": "someone-elses-model"})),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        "{body}"
    );
    assert_eq!(body["error"], "model_not_offered");
    assert_eq!(server.seen().len(), before);
    let (status, body) = call(
        &f.state,
        "POST",
        &uri,
        Some(json!({"message": "Hi", "effort": "ludicrous"})),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        "{body}"
    );

    // An allow-list narrows what may be picked.
    stored::save_for_project(
        &pool,
        tenant,
        project,
        &[("LLM_CHAT_MODELS", Some("model-b"))],
    )
    .await;
    let (_, list) = call(&f.state, "GET", &models, None).await;
    let ids: Vec<&str> = list["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["model-a", "model-b"],
        "the default stays; others go"
    );
    let (status, _) = call(
        &f.state,
        "POST",
        &uri,
        Some(json!({"message": "Hi", "model": "model-c"})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
