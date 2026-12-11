// SPDX-License-Identifier: Apache-2.0
//! The chat asks the person: "if LLM
//! doesn't get it clear or have any question it should be able to ask with
//! fixed option and an option with something else where use can write
//! something out of provided options.".
//!
//! * `ask_question` is offered to a person's chat and waits for the answer:
//!   the card is on the live feed and on the pending reply;
//! * only the question's own labels are taken; "Something else" carries the
//!   person's words, checked like a message (no credentials);
//! * the model goes on in the same turn with the answer; the reply keeps the
//!   question and its answer;
//! * the Tools page switch takes it away.

use std::time::Duration;

use serde_json::{json, Value};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn asks_where(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "ask_question", "args": {
                "question": "Which environment should I check?",
                "options": [
                    {"label": "Staging", "description": "the pre-release cluster"},
                    {"label": "Production"}
                ]
            }},
        ]));
    }
    let said = tool_results(prompt)
        .into_iter()
        .find(|r| r["tool"] == "ask_question")
        .map(|r| r["result"].to_string())
        .unwrap_or_default();
    answer(json!([{"text": format!("You answered {said}"), "citation_ids": []}]))
}

async fn waiting_question(session: uuid::Uuid) -> korestra_api::turn_feed::Question {
    for _ in 0..200 {
        if let Some(q) = korestra_api::turn_feed::get(session).and_then(|f| f.state().question) {
            return q;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the turn asks its question");
}

#[tokio::test]
async fn a_chat_asks_with_fixed_options_and_something_else_and_goes_on_with_the_answer() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let pid = *f.project.as_uuid();
    let session = korestra_api::chat::create_session(&pool, f.ctx, f.project, "check")
        .await
        .unwrap();
    let (m, prompts) = model(asks_where);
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
        "Is it healthy?".into(),
        korestra_api::chat::TurnOptions {
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let q = waiting_question(session.id).await;
    assert_eq!(q.question, "Which environment should I check?");
    let labels: Vec<&str> = q.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, ["Staging", "Production"]);
    assert_eq!(
        q.options[0].description.as_deref(),
        Some("the pre-release cluster")
    );

    // The pending reply carries it too, for a page that polls or reloads.
    let base = format!("/api/v1/projects/{pid}/chats/{}", session.id);
    let mut view = Value::Null;
    for _ in 0..100 {
        view = call(&f.state, "GET", &base, None).await.1;
        if view["messages"][1]["reply"]["question"]["id"] == json!(q.id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        view["messages"][1]["reply"]["question"]["id"],
        json!(q.id),
        "{view}"
    );

    let url = format!("{base}/questions/{}", q.id);
    // A label the question does not have is refused; so is a credential.
    let (status, body) = call(&f.state, "POST", &url, Some(json!({"chose": ["Dev"]}))).await;
    assert_eq!(status.as_u16(), 422, "{body}");
    let (status, body) = call(
        &f.state,
        "POST",
        &url,
        Some(
            json!({"chose": [], "other": "use ghp_0123456789abcdefghijABCDEFGHIJ012345 to log in"}),
        ),
    )
    .await;
    assert_eq!(status.as_u16(), 400, "checked like a message: {body}");
    assert_eq!(body["error"], "message_contains_secret");
    // Nothing at all is not an answer.
    let (status, _) = call(&f.state, "POST", &url, Some(json!({"chose": []}))).await;
    assert_eq!(status.as_u16(), 422);

    let (status, body) = call(
        &f.state,
        "POST",
        &url,
        Some(json!({"chose": ["Staging"], "other": "and the EU replica"})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{body}");
    handle.await.unwrap();
    let (status, _) = call(&f.state, "POST", &url, Some(json!({"chose": ["Staging"]}))).await;
    assert_eq!(status.as_u16(), 404, "an answered question is gone");

    let all = prompts.lock().unwrap().join("\n");
    assert!(all.contains("- ask_question"), "offered to the chat: {all}");
    assert!(
        all.contains("Something else"),
        "the model knows the person may write their own"
    );
    let view = korestra_api::chat::load_session(&pool, f.ctx, f.project, None, session.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages.last().unwrap().reply.clone().unwrap();
    let text = reply["sections"][0]["text"].as_str().unwrap_or("");
    assert!(
        text.contains("Staging") && text.contains("and the EU replica"),
        "the model went on with the answer in the same turn: {reply}"
    );
    assert_eq!(reply["questions"][0]["question"], q.question);
    assert_eq!(reply["questions"][0]["answer"]["chose"], json!(["Staging"]));
    assert_eq!(
        reply["questions"][0]["answer"]["other"],
        "and the EU replica"
    );
    assert!(reply.get("question").is_none(), "nothing waits once done");
    let steps = reply["steps"].to_string();
    assert!(steps.contains("ask_question"), "{steps}");
}

#[tokio::test]
async fn the_tools_page_switch_takes_the_question_tool_away() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let (status, body) = call(
        &f.state,
        "PUT",
        "/api/v1/tools",
        Some(json!({"switches": {"ask_question": false}})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{body}");
    let session = korestra_api::chat::create_session(&pool, f.ctx, f.project, "check")
        .await
        .unwrap();
    let (m, prompts) = model(asks_where);
    korestra_api::chat::start_turn(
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
        "Is it healthy?".into(),
        korestra_api::chat::TurnOptions {
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let all = prompts.lock().unwrap().join("\n");
    assert!(!all.contains("- ask_question"), "not offered: {all}");
    assert!(
        all.contains("ask_question is turned off"),
        "a call is refused as switched off: {all}"
    );
}
