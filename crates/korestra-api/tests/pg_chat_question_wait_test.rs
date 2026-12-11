// SPDX-License-Identifier: Apache-2.0
//! A question nobody answers:
//! after the wait the model is told so and finishes by asking in words; the
//! reply keeps the unanswered question. Its own test binary: it shortens the
//! wait for the whole process.

use std::time::Duration;

use serde_json::json;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn asks(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "ask_question", "args": {
                "question": "Which release?",
                "options": [{"label": "4.2"}, {"label": "4.3"}]
            }},
        ]));
    }
    let said = tool_results(prompt)
        .into_iter()
        .find(|r| r["tool"] == "ask_question")
        .map(|r| r["result"].to_string())
        .unwrap_or_default();
    answer(json!([{"text": format!("Which release do you mean? ({said})"), "citation_ids": []}]))
}

#[tokio::test]
async fn an_unanswered_question_ends_the_wait_and_stays_on_the_reply() {
    std::env::set_var("KORESTRA_CHAT_QUESTION_WAIT_SECS", "1");
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let session = korestra_api::chat::create_session(&pool, f.ctx, f.project, "check")
        .await
        .unwrap();
    let (m, _) = model(asks);
    let handle = korestra_api::chat::start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        session.id,
        "What shipped?".into(),
        korestra_api::chat::TurnOptions {
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("the wait ends by itself")
        .unwrap();
    let view = korestra_api::chat::load_session(&pool, f.ctx, f.project, None, session.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages.last().unwrap().reply.clone().unwrap();
    let text = reply["sections"][0]["text"].as_str().unwrap_or("");
    assert!(text.contains("no_answer"), "the model was told: {reply}");
    assert_eq!(reply["questions"][0]["question"], "Which release?");
    assert!(reply["questions"][0]["answer"].is_null(), "{reply}");
    assert_eq!(
        reply["questions"][0]["options"][1]["label"], "4.3",
        "the card stays, to answer by sending a message"
    );
}
