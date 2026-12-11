// SPDX-License-Identifier: Apache-2.0
//! A configured model the endpoint does not offer (seen live:
//! `LLM_MODEL=qwen-3.7-flash` when the endpoint's id is `qwen3.7-flash`).
//! Every question then failed with a 404 that the screens did not explain,
//! and the chat screen listed the missing model as if it were offered.
//!
//! The model is the project's own, as its Settings page keeps it.

use serde_json::json;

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
async fn a_configured_model_the_endpoint_does_not_offer_is_named_with_a_suggestion() {
    let f = fixture().await; // clears LLM_* for a clean start
    let server = FakeHttp::start(|r| match r.path.as_str() {
        "/v1/models" => (
            200,
            json!({"object": "list", "data": [
                {"id": "qwen3.7-flash", "label": "Qwen3.7 Flash"},
                {"id": "glm-5.3", "label": "GLM-5.3"}
            ]})
            .to_string(),
        ),
        "/v1/chat/completions" if r.json()["model"] == "qwen-3.7-flash" => (
            404,
            json!({"error": {"message": "Model 'qwen-3.7-flash' is not available.",
                             "type": "model_not_found", "code": "model_not_found"}})
            .to_string(),
        ),
        "/v1/chat/completions" => (
            200,
            json!({"choices": [{"message": {"role": "assistant", "content":
                json!({"type": "answer", "abstained": false, "uncertainty": [], "followup_questions": [],
                       "sections": [{"text": "Hello.", "citation_ids": []}]}).to_string()
            }}]})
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
            ("LLM_MODEL", Some("qwen-3.7-flash")),
        ],
    )
    .await;

    // The chat screen is told the default is not offered, and what is close.
    let (status, list) = call(
        &f.state,
        "GET",
        &format!("/api/v1/models?project={}", f.project),
        None,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{list}");
    assert_eq!(list["default_model"], "qwen-3.7-flash");
    assert_eq!(list["default_offered"], false, "{list}");
    assert_eq!(list["suggestion"], "qwen3.7-flash", "{list}");
    let ids: Vec<&str> = list["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["qwen3.7-flash", "glm-5.3"],
        "not listed as offered"
    );
    let note = list["note"].as_str().unwrap_or_default();
    assert!(
        note.contains("qwen-3.7-flash") && note.contains("qwen3.7-flash"),
        "{note}"
    );
    assert!(
        !note.contains("in the environment"),
        "project settings should not tell users to edit env vars: {note}"
    );

    // So is Review, for the extraction model.
    let (status, st) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/distill", f.project),
        None,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{st}");
    let warning = st["model_warning"].as_str().unwrap_or_default();
    assert!(
        warning.contains("not offered") && warning.contains("qwen3.7-flash"),
        "{st}"
    );

    // A question with the default says what is wrong and what to do.
    let (status, reply) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/chat", f.project),
        Some(json!({"message": "Hi"})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{reply}");
    let notes = reply["notes"].to_string();
    assert!(
        notes.contains("not offered by the endpoint")
            && notes.contains("did you mean 'qwen3.7-flash'"),
        "{notes}"
    );
    assert!(!notes.contains("bounded retries"), "{notes}");

    // Picking the suggested model works.
    let (status, reply) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/chat", f.project),
        Some(json!({"message": "Hi", "model": "qwen3.7-flash"})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{reply}");
    assert_eq!(reply["model"], "qwen3.7-flash", "{reply}");
    assert_eq!(reply["mode"], "model", "{reply}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
