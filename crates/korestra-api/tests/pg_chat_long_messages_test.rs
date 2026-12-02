// SPDX-License-Identifier: Apache-2.0
//! A longer chat message,
//! on a real ledger: a question up to 100 000 characters is
//! taken, one longer is refused before anything is sent, and an earlier long
//! question reaches the model whole on the next turn.

use serde_json::json;

use korestra_api::chat::{create_session, start_turn, TurnOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const OPTS: TurnOptions = TurnOptions {
    include_sources: true,
    include_pending: false,
};

fn answers_at_once(_prompt: &str) -> String {
    answer(json!([{"text": "Noted.", "citation_ids": []}]))
}

fn long_question(chars: usize) -> String {
    let line = "The plant's order desk must route every bulk enquiry to the regional team. ";
    line.repeat(chars / line.len() + 1)
        .chars()
        .take(chars)
        .collect()
}

#[tokio::test]
async fn a_long_question_is_taken_whole_and_too_long_is_refused() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let chats = format!("/api/v1/projects/{}/chats", f.project);

    // 99 000 characters: taken (it was refused above 4 000).
    let (status, body) = call(
        &f.state,
        "POST",
        &chats,
        Some(json!({"message": long_question(99_000)})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");

    // Past 100 000: refused before any model or session.
    let (status, body) = call(
        &f.state,
        "POST",
        &chats,
        Some(json!({"message": long_question(100_001)})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "message_too_long");

    // An earlier 20 000-character question reaches the model whole on the
    // next turn (earlier turns were cut to 3 000).
    let first = long_question(20_000);
    let s = create_session(&pool, f.ctx, f.project, &first)
        .await
        .unwrap();
    let mut prompts = None;
    for q in [first.clone(), "And what about returns?".to_string()] {
        let (m, seen) = model(answers_at_once);
        prompts = Some(seen);
        start_turn(
            korestra_api::OwnedRunCtx {
                pool: pool.clone(),
                evidence: f.state.evidence.clone(),
                model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
                live: None,
                context: f.ctx,
                project: f.project,
                scope: None,
            },
            s.id,
            q,
            OPTS,
        )
        .await
        .unwrap()
        .await
        .unwrap();
    }
    let prompts = prompts.unwrap();
    let prompts = prompts.lock().unwrap().clone();
    let second = messages_of(prompts.last().unwrap());
    let earlier = second
        .iter()
        .find(|(r, c)| r == "user" && c.starts_with("The plant's order desk"))
        .map(|(_, c)| c.clone())
        .unwrap_or_default();
    assert_eq!(
        earlier.chars().count(),
        20_000,
        "the earlier question reaches the model whole"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
