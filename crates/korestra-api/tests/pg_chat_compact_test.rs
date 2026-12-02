// SPDX-License-Identifier: Apache-2.0
//! `/compact` in chat: the conversation is compacted into a summary, and the
//! older messages are not sent again.
//!
//! On a real ledger, with a model that records what it is sent.

use serde_json::json;

use korestra_api::chat::{
    create_session, load_session, start_compaction, start_turn, ChatError, TurnOptions,
};
use korestra_model::ModelService;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const OPTS: TurnOptions = TurnOptions {
    include_sources: true,
    include_pending: false,
};

const SUMMARY: &str = "## What the person is doing\n- Working out how clients send the JWT: in a \
                       `token` request header, not Authorization. SUMMARY-MARKER";

/// Answers the compaction request with a summary and every chat step with a
/// reply that repeats the question.
fn respond(prompt: &str) -> String {
    if prompt.contains("Compact the CONVERSATION below") {
        return SUMMARY.into();
    }
    answer(json!([{"text": format!("Reply to: {}", question_of(prompt)), "citation_ids": []}]))
}

async fn ask(f: &Fixture, session: uuid::Uuid, q: &str) -> Vec<String> {
    let (m, prompts): (ModelService, _) = model(respond);
    start_turn(
        korestra_api::OwnedRunCtx {
            pool: f.pg.pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        session,
        q.into(),
        OPTS,
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    sent
}

async fn compact(
    f: &Fixture,
    session: uuid::Uuid,
    focus: Option<&str>,
) -> Result<Vec<String>, ChatError> {
    let (m, prompts): (ModelService, _) = model(respond);
    start_compaction(
        f.pg.pool.clone(),
        Some((m, "fake".into(), None)),
        f.ctx,
        f.project,
        None,
        session,
        focus.map(String::from),
    )
    .await?
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    Ok(sent)
}

#[tokio::test]
async fn after_a_compaction_the_older_messages_are_not_sent() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    ask(&f, s.id, "How are tokens sent?").await;
    let before = ask(&f, s.id, "Why a header and not Authorization?").await;
    assert!(
        before[0].contains("How are tokens sent?"),
        "without a compaction the first question is still sent"
    );

    let summarising = compact(&f, s.id, None).await.unwrap();
    assert_eq!(summarising.len(), 1, "one model call writes the summary");
    assert!(
        summarising[0].contains("How are tokens sent?")
            && summarising[0].contains("Reply to: Why a header and not Authorization?"),
        "the summary is written from the whole conversation"
    );

    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let last = view.messages.last().unwrap();
    assert_eq!(last.kind, "compact");
    assert_eq!(last.status, "complete");
    assert!(last.text.contains("SUMMARY-MARKER"), "{}", last.text);
    assert_eq!(
        view.messages.len(),
        5,
        "the older messages stay in the chat"
    );
    assert!(!view.pending);

    let after = ask(&f, s.id, "And how long does a token live?").await;
    let prompt = after.last().unwrap();
    assert!(prompt.contains("SUMMARY-MARKER"), "the summary is sent");
    assert!(
        prompt.contains("SUMMARY OF THE EARLIER CONVERSATION"),
        "and said to be a summary"
    );
    assert!(prompt.contains("And how long does a token live?"));
    assert!(
        !prompt.contains("How are tokens sent?")
            && !prompt.contains("Reply to: Why a header and not Authorization?"),
        "the messages before the compaction are not sent:\n{prompt}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_second_compaction_summarises_the_first_summary_and_what_followed() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    ask(&f, s.id, "How are tokens sent?").await;
    compact(&f, s.id, None).await.unwrap();
    // Nothing was said since: nothing to compact.
    assert!(matches!(
        compact(&f, s.id, None).await,
        Err(ChatError::NothingToCompact)
    ));
    ask(&f, s.id, "What about expiry?").await;

    let second = compact(&f, s.id, Some("keep the expiry decision"))
        .await
        .unwrap();
    let prompt = &second[0];
    assert!(
        prompt.contains("SUMMARY-MARKER"),
        "the old summary is carried"
    );
    assert!(prompt.contains("What about expiry?"));
    assert!(
        !prompt.contains("How are tokens sent?"),
        "turns already summarised are not sent again"
    );
    assert!(
        prompt.contains("keep the expiry decision"),
        "what the person asked to keep goes to the model"
    );
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        view.messages.iter().filter(|m| m.kind == "compact").count(),
        2
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn nothing_is_compacted_in_an_empty_chat_or_while_a_reply_is_written() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "Empty")
        .await
        .unwrap();
    assert!(matches!(
        compact(&f, s.id, None).await,
        Err(ChatError::NothingToCompact)
    ));

    // A reply is pending: the compaction waits for it.
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (m, _prompts) = gated_model(respond, Some(gate.clone()));
    let running = start_turn(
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
        "How are tokens sent?".into(),
        OPTS,
    )
    .await
    .unwrap();
    assert!(matches!(
        compact(&f, s.id, None).await,
        Err(ChatError::TurnInProgress)
    ));
    gate.add_permits(10);
    running.await.unwrap();

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Cites `claim` on the compaction row, as if the conversation it summarises
/// had rested on it.
async fn cite_on_summary(f: &Fixture, session: uuid::Uuid, claim: uuid::Uuid) {
    sqlx::query(
        "UPDATE chat_messages SET citations = $3
          WHERE session_id = $1 AND kind = 'compact' AND tenant_id = $2",
    )
    .bind(session)
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(json!([{ "kind": "claim", "id": claim }]))
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_summary_goes_with_the_claim_it_rests_on_and_the_older_messages_do_not_come_back_by_it() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    ask(&f, s.id, "How are tokens sent?").await;
    compact(&f, s.id, None).await.unwrap();
    let claim = uuid::Uuid::new_v4();
    cite_on_summary(&f, s.id, claim).await;

    // Delivery: the claim is not one this caller may be given. The summary
    // is replaced by the withdrawn marker; the messages it covers are still
    // not sent (they were summarised, not deleted).
    let after = ask(&f, s.id, "And how long does a token live?").await;
    let prompt = after.last().unwrap();
    assert!(!prompt.contains("SUMMARY-MARKER"), "{prompt}");
    assert!(
        prompt.contains("The summary of the earlier conversation was withdrawn"),
        "{prompt}"
    );
    assert!(!prompt.contains("How are tokens sent?"));

    // Revocation: the stored summary is cleared for good, as any reply is,
    // and the conversation falls back to the messages still deliverable.
    let purged = korestra_storage::chat::purge_claim(
        &pool,
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
        claim,
    )
    .await
    .unwrap();
    assert_eq!(purged, 1);
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let row = view.messages.iter().find(|m| m.kind == "compact").unwrap();
    assert_eq!(row.status, "withdrawn");
    assert!(row.text.is_empty());
    let again = ask(&f, s.id, "Anything else?").await;
    let prompt = again.last().unwrap();
    assert!(!prompt.contains("SUMMARY-MARKER"));
    assert!(
        prompt.contains("How are tokens sent?"),
        "the messages before it are the history again"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_failed_compaction_changes_nothing() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    ask(&f, s.id, "How are tokens sent?").await;
    // A model that writes nothing.
    fn silent(_: &str) -> String {
        String::new()
    }
    let (m, _) = model(silent);
    start_compaction(
        pool.clone(),
        Some((m, "fake".into(), None)),
        f.ctx,
        f.project,
        None,
        s.id,
        None,
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let row = view.messages.last().unwrap();
    assert_eq!(
        (row.kind.as_str(), row.status.as_str()),
        ("compact", "failed")
    );
    assert!(row.text.contains("Nothing changed"), "{}", row.text);
    assert!(!view.pending);
    // The next question still carries the whole conversation.
    let after = ask(&f, s.id, "And expiry?").await;
    assert!(after.last().unwrap().contains("How are tokens sent?"));
    // …and it can be tried again.
    compact(&f, s.id, None).await.unwrap();

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn the_http_route_refuses_what_cannot_be_compacted_and_says_why() {
    use axum::http::StatusCode;
    let f = fixture().await;
    let base = format!("/api/v1/projects/{}/chats", f.project);

    // Someone else's (here: no) chat is not found.
    let unknown = uuid::Uuid::new_v4();
    let (status, body) = call(
        &f.state,
        "POST",
        &format!("{base}/{unknown}/compact"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // A chat with an exchange, but no chat model configured (the answer was
    // extractive): compaction is written by the model, so it says so.
    let (status, created) = call(
        &f.state,
        "POST",
        &base,
        Some(json!({"message": "How are tokens sent?"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let id = created["session"]["id"].as_str().unwrap().to_string();
    for _ in 0..100 {
        let (_, view) = call(&f.state, "GET", &format!("{base}/{id}"), None).await;
        if view["pending"] == false {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let (status, body) = call(
        &f.state,
        "POST",
        &format!("{base}/{id}/compact"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "compaction_needs_model");

    let (status, body) = call(
        &f.state,
        "POST",
        &format!("{base}/{id}/compact"),
        Some(json!({"focus": "x".repeat(2_001)})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "focus_too_long");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
