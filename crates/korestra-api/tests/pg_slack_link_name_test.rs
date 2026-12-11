// SPDX-License-Identifier: Apache-2.0
//! A Slack channel link is named by the channel's name when the project's
//! Slack login can read it:
//! "Slack channel #general", not "Slack channel C0123ABCD".
//!
//! One test in this file on purpose: it sets process environment (where
//! Slack is). Slack is a loopback stand-in answering `conversations.info` as
//! Slack documents it; the login is the install's own.

use serde_json::{json, Value};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-model/tests/support/fake_http.rs"]
mod fake_http;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;
use fake_http::FakeHttp;

fn labels(project: &Value) -> Vec<String> {
    project["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["label"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_slack_channel_link_is_named_by_the_channel() {
    let f = fixture().await;
    let slack = FakeHttp::start(|r| {
        if r.path.starts_with("/api/conversations.info") && r.path.contains("C0123ABCD") {
            (
                200,
                json!({"ok": true, "channel": {"id": "C0123ABCD", "name": "general"}}).to_string(),
            )
        } else {
            (
                200,
                json!({"ok": false, "error": "channel_not_found"}).to_string(),
            )
        }
    })
    .await;
    std::env::set_var("SLACK_URL", &slack.base);
    korestra_api::connections::use_memory_secrets();
    korestra_api::connections::register_pool(f.pg.pool.clone());
    korestra_api::connections::apply_values(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        "slack",
        json!({"SLACK_USER_TOKEN": "xoxp-test-never-shown"})
            .as_object()
            .unwrap(),
    )
    .await
    .unwrap();
    let p = f.project.as_uuid();

    let (status, body) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{p}/links"),
        Some(json!({"url": "https://acme.slack.com/archives/C0123ABCD https://acme.slack.com/archives/C0NOTFOUND"})),
    )
    .await;
    assert_eq!(status.as_u16(), 201, "{body}");
    let (_, project) = call(&f.state, "GET", &format!("/api/v1/projects/{p}"), None).await;
    let labels = labels(&project);
    assert!(
        labels.contains(&"Slack channel #general".to_string()),
        "{labels:?}"
    );
    // A channel whose name cannot be read keeps its id.
    assert!(
        labels.contains(&"Slack channel C0NOTFOUND".to_string()),
        "{labels:?}"
    );

    std::env::remove_var("SLACK_URL");
}
