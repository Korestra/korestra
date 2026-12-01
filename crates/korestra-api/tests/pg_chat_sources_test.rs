// SPDX-License-Identifier: Apache-2.0
//! A citation says where it comes from in words and links to the original
//! (seen live: memory sources showed only "1572865#chars=41-175"
//! or a bare commit sha — no tool, no title, nothing to open).

use serde_json::json;

use korestra_api::chat::{chat_turn, ChatInput};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn reader(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "search_memory", "args": {"query": "JWT header"}}]));
    }
    let m = id_with(prompt, "token").expect("a memory item was found");
    answer(json!([{"text": "Clients send the JWT in a token header.", "citation_ids": [m]}]))
}

#[tokio::test]
async fn a_citation_names_its_tool_and_title_and_links_to_the_original() {
    let f = fixture().await;
    sqlx::query(
        "UPDATE source_revisions SET metadata = $2
          WHERE id = $1",
    )
    .bind(f.slack_rev)
    .bind(json!({"title": "#eng: API clients must send the JWT",
                 "evidence_url": "https://acme.slack.com/archives/C1/p1"}))
    .execute(&f.pg.pool)
    .await
    .unwrap();

    // A new reply.
    let (svc, _) = model(reader);
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &ChatInput {
            message: "Which header carries the JWT?".into(),
            history: vec![],
            include_sources: false,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let c = serde_json::to_value(&reply.sections[0].citations[0]).unwrap();
    assert_eq!(c["kind"], "claim", "{c}");
    assert_eq!(c["source_provider"], "slack", "{c}");
    assert_eq!(
        c["source_title"], "#eng: API clients must send the JWT",
        "{c}"
    );
    assert_eq!(
        c["source_url"], "https://acme.slack.com/archives/C1/p1",
        "{c}"
    );

    // A stored reply, read back later (written before titles existed).
    let (status, created) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/chats", f.project),
        Some(json!({"message": "Which header carries the JWT?"})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{created}");
    let id = created["session"]["id"].as_str().unwrap().to_string();
    let mut opened = serde_json::Value::Null;
    for _ in 0..80 {
        opened = call(
            &f.state,
            "GET",
            &format!("/api/v1/projects/{}/chats/{id}", f.project),
            None,
        )
        .await
        .1;
        if opened["pending"] == false {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let cite = &opened["messages"][1]["reply"]["sections"][0]["citations"][0];
    assert_eq!(cite["source_provider"], "slack", "{opened}");
    assert_eq!(
        cite["source_url"], "https://acme.slack.com/archives/C1/p1",
        "{opened}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
