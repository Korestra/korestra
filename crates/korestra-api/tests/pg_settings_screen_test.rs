// SPDX-License-Identifier: Apache-2.0
//! The model settings screen says what is in use and offers the provider's
//! models.
//!
//! * `GET …/settings` returns `effective`: where the project's model comes
//!   from now, its provider and model;
//! * the older alias `KORESTRA_AUTO_DISTILL` is not on the screen;
//! * `POST …/model/test` lists the provider's models for the project's own
//!   model, and names a model the list does not have.
//!
//! Everything is the project's own, saved on its Settings page.

use serde_json::{json, Value};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-model/tests/support/fake_http.rs"]
mod fake_http;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;
use fake_http::FakeHttp;

fn names(body: &Value) -> Vec<String> {
    body["settings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_settings_screen_says_which_model_is_in_use_and_lists_the_providers_models() {
    let f = fixture().await; // clears LLM_* for a clean start
    let server = FakeHttp::start(|r| match r.path.as_str() {
        "/v1/models" if r.header("authorization") == Some("Bearer test-key-never-shown") => (
            200,
            json!({"object": "list", "data": [
                {"id": "model-a", "name": "Acme: Model A", "context_length": 64000,
                 "top_provider": {"max_completion_tokens": 8000},
                 "supported_parameters": ["max_tokens", "reasoning_effort"],
                 "pricing": {"prompt": "0.000001", "completion": "0.000002"}},
                {"id": "model-b", "supported_parameters": ["max_tokens"]}
            ]})
            .to_string(),
        ),
        "/v1/models" => (
            401,
            json!({"error": {"message": "invalid key"}}).to_string(),
        ),
        _ => (404, "{}".into()),
    })
    .await;
    let p = f.project.as_uuid();

    // Nothing set anywhere: no model, said plainly.
    let (status, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{p}/settings"),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{body}");
    assert_eq!(body["effective"]["configured"], false, "{body}");
    assert_eq!(body["effective"]["from"], "none", "{body}");
    assert!(
        !names(&body).contains(&"KORESTRA_AUTO_DISTILL".to_string()),
        "older alias hidden"
    );

    // An endpoint and its key but no model yet: the list is what a model is
    // chosen from, so it is read anyway (a browser pass once found "No model
    // is set yet: choose a provider and give its key first" there).
    let (status, saved) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{p}/settings"),
        Some(json!({"settings": {
            "LLM_BASE_URL": format!("{}/v1", server.base),
            "LLM_API_KEY": "test-key-never-shown",
        }})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{saved}");
    let (status, test) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{p}/model/test"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{test}");
    assert_eq!(test["ok"], true, "{test}");
    assert_eq!(test["models"].as_array().map(Vec::len), Some(2), "{test}");
    assert_eq!(test["model"], "", "no model is chosen yet: {test}");

    // A model of the project's endpoint: from the project.
    let (status, saved) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{p}/settings"),
        Some(json!({"settings": {"LLM_MODEL": "model-a"}})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{saved}");
    let (_, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{p}/settings"),
        None,
    )
    .await;
    assert_eq!(body["effective"]["from"], "project", "{body}");
    assert_eq!(body["effective"]["provider"], "openai", "{body}");
    assert_eq!(body["effective"]["model"], "model-a", "{body}");
    assert!(
        !body.to_string().contains("test-key-never-shown"),
        "a key never comes back"
    );

    // The project picks another model and a chat model.
    let (status, saved) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{p}/settings"),
        Some(json!({"settings": {"LLM_MODEL": "model-c", "LLM_CHAT_MODEL": "model-b"}})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{saved}");
    let (_, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{p}/settings"),
        None,
    )
    .await;
    assert_eq!(body["effective"]["model"], "model-c", "{body}");
    assert_eq!(body["effective"]["chat_model"], "model-b", "{body}");

    // The provider's list, and that model-c is not on it.
    let (status, test) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{p}/model/test"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{test}");
    let ids: Vec<&str> = test["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["model-a", "model-b"], "{test}");
    // What the provider says about each: name, window, most written,
    // efforts, prices.
    let a = &test["models"][0];
    assert_eq!(a["label"], "Acme: Model A", "{test}");
    assert_eq!(a["context_tokens"], 64000);
    assert_eq!(a["max_output_tokens"], 8000);
    assert!(a["efforts"].as_array().unwrap().iter().any(|e| e == "high"));
    assert_eq!(a["prices"]["input"], 1.0, "{test}");
    assert!(test["models"][1]["efforts"].as_array().unwrap().is_empty());
    // A model no list names reads as a name, not an id.
    assert_eq!(test["model_label"], "Model C", "{test}");
    assert_eq!(test["model"], "model-c", "{test}");
    assert_eq!(test["model_listed"], false, "{test}");
    assert!(!test.to_string().contains("test-key-never-shown"));

    // Replacing the key with a bad one fails the live check immediately
    // rather than answering from the earlier list cache.
    let (status, saved) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{p}/settings"),
        Some(json!({"settings": {"LLM_API_KEY": "wrong-key"}})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{saved}");
    let (status, failed) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{p}/model/test"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{failed}");
    assert_eq!(failed["ok"], false, "{failed}");
}
