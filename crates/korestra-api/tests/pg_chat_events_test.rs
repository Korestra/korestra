// SPDX-License-Identifier: Apache-2.0
//! A chat turn tells the page what is happening as it happens:
//! a status per
//! model call, each tool step when it starts and when it ends, and the
//! answer's text as it arrives — then the verified reply.

use serde_json::json;

use korestra_api::chat::{chat_turn, ChatInput, TurnEvent};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn reader(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "search_memory", "args": {"query": "JWT header"}}]));
    }
    let m = id_with(prompt, "token").expect("a memory item");
    format!(
        "Clients send the JWT in a `token` header [{m}].\n\nFollow-up:\n- Why not the Authorization header?"
    )
}

#[tokio::test]
async fn a_turn_reports_status_tool_steps_and_text_as_they_happen() {
    let f = fixture().await;
    let (svc, _) = model(reader);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
    let mut t = turn(&f, Some((&svc, "fake-model")), None, None);
    t.events = Some(tx);
    let reply = chat_turn(
        t,
        &ChatInput {
            message: "Which header carries the JWT?".into(),
            history: vec![],
            include_sources: false,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    let kinds: Vec<String> = events
        .iter()
        .map(|e| match e {
            TurnEvent::Status { .. } => "status".to_string(),
            TurnEvent::ToolStart { tool, .. } => format!("start {tool}"),
            TurnEvent::ToolDone { step } => format!("done {}", step.tool),
            TurnEvent::Text { .. } => "text".to_string(),
            TurnEvent::Thinking { .. } => "thinking".to_string(),
            TurnEvent::Reset => "reset".to_string(),
            TurnEvent::Approval { .. } | TurnEvent::Approved { .. } => "approval".to_string(),
            TurnEvent::Question(_) | TurnEvent::Answered { .. } => "question".to_string(),
            TurnEvent::Context(_) => "context".to_string(),
            TurnEvent::Usage(_) => "usage".to_string(),
        })
        .collect();
    let first = |k: &str| kinds.iter().position(|x| x == k).unwrap_or(usize::MAX);
    assert!(first("status") < first("start search_memory"), "{kinds:?}");
    assert!(
        first("start search_memory") < first("done search_memory"),
        "{kinds:?}"
    );
    assert!(first("done search_memory") < first("text"), "{kinds:?}");
    // Each model call says how full the context is, before it is asked.
    assert!(first("context") < first("start search_memory"), "{kinds:?}");
    assert!(
        kinds.iter().filter(|k| *k == "context").count() >= 2,
        "{kinds:?}"
    );
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            TurnEvent::Text { delta } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.contains("`token` header"), "{text}");
    assert!(
        !text.contains("\"type\""),
        "a tool-call object is never shown as text: {text}"
    );

    // The stored reply is the verified one: Markdown answer, cited, with
    // its follow-up questions.
    assert_eq!(reply.mode, "model", "{reply:?}");
    assert_eq!(
        reply.sections[0].text,
        "Clients send the JWT in a `token` header."
    );
    assert_eq!(reply.sections[0].citations[0].kind, "claim");
    assert_eq!(
        reply.followup_questions,
        vec!["Why not the Authorization header?"]
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
