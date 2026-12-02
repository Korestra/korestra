// SPDX-License-Identifier: Apache-2.0
//! Stored chat sessions, on a real ledger.
//!
//! - two sessions can be waiting on the model at the same time, and each
//!   continues from its own stored history (the server owns the transcript);
//! - one turn at a time per session; an interrupted turn does not block it;
//! - a stored reply is re-authorized on every read: a revoked claim withdraws
//!   it AND purges its text; a source I can no longer read hides it;
//! - nobody else can list, open, continue or delete my chats;
//! - the HTTP surface: create, list, open, continue, delete.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use uuid::Uuid;

use korestra_api::chat::{
    create_session, delete_session, list_sessions, load_session, start_turn, ChatError, TurnOptions,
};
use korestra_domain::{PrincipalId, RequestContext};
use korestra_storage::policy::SourceScope;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const OPTS: TurnOptions = TurnOptions {
    include_sources: true,
    include_pending: false,
};

/// Search memory for the question, then answer "Answer about <question>",
/// cited to what was found.
fn cite_claim(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "search_memory", "args": {"query": "JWT token header"}}]));
    }
    let found = id_with(prompt, "`token` request header");
    json!({
        "type": "answer", "abstained": false,
        "sections": [{"text": format!("Answer about {}", question_of(prompt)),
                      "citation_ids": found.into_iter().collect::<Vec<_>>()}],
        "uncertainty": [], "followup_questions": ["And then?"]
    })
    .to_string()
}

/// Search sources, then answer "Commit says one hour", cited to the commit.
fn cite_commit(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "search_sources", "args": {"query": "JWT token expire"}}]));
    }
    let commit = id_with(prompt, "expiresIn").expect("the commit was found");
    answer(json!([{"text": "Commit says one hour.", "citation_ids": [commit]}]))
}

#[tokio::test]
async fn two_sessions_think_at_once_and_each_continues_its_own_conversation() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let gate = Arc::new(Semaphore::new(0));

    let a = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    let b = create_session(&pool, f.ctx, f.project, "When do tokens expire?")
        .await
        .unwrap();
    assert_eq!(a.title, "How are tokens sent?");

    let (ma, _) = gated_model(cite_claim, Some(gate.clone()));
    let turn_a = start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((ma, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        a.id,
        "How are tokens sent?".into(),
        OPTS,
    )
    .await
    .expect("turn A starts");
    let (mb, _) = gated_model(cite_claim, Some(gate.clone()));
    let turn_b = start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((mb, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        b.id,
        "When do tokens expire?".into(),
        OPTS,
    )
    .await
    .expect("turn B starts while A is still thinking");

    // Both are waiting on the model at the same moment.
    let listed = list_sessions(&pool, f.ctx, f.project).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|s| s.pending), "{listed:?}");
    let pending_a = load_session(&pool, f.ctx, f.project, None, a.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending_a.messages.len(), 2, "question stored at once");
    assert_eq!(pending_a.messages[1].status, "pending");

    // One turn at a time per session.
    let (again, _) = model(cite_claim);
    let refused = start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((again, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        a.id,
        "Hello?".into(),
        OPTS,
    )
    .await;
    assert!(
        matches!(refused, Err(ChatError::TurnInProgress)),
        "{refused:?}"
    );

    gate.add_permits(4);
    turn_a.await.unwrap();
    turn_b.await.unwrap();

    let done_a = load_session(&pool, f.ctx, f.project, None, a.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done_a.messages[1].status, "complete");
    assert_eq!(done_a.messages[1].text, "Answer about How are tokens sent?");
    let reply = done_a.messages[1]
        .reply
        .as_ref()
        .expect("verified reply stored");
    assert_eq!(reply["sections"][0]["citations"][0]["kind"], "claim");
    assert_eq!(reply["followup_questions"][0], "And then?");

    // Continue A: the model sees A's conversation, never B's.
    let (mc, prompts) = model(cite_claim);
    start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((mc, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        a.id,
        "Why that header?".into(),
        OPTS,
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let sent = prompts.lock().unwrap()[0].clone();
    assert!(sent.contains("Answer about How are tokens sent?"), "{sent}");
    assert!(!sent.contains("When do tokens expire?"), "B leaked into A");
    let a4 = load_session(&pool, f.ctx, f.project, None, a.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a4.messages.len(), 4);
    // Most recently active first.
    let listed = list_sessions(&pool, f.ctx, f.project).await.unwrap();
    assert_eq!(listed[0].id, a.id);
    assert!(listed.iter().all(|s| !s.pending));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_stored_reply_is_withdrawn_when_its_claim_is_revoked_and_its_text_purged() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    let (m, _) = model(cite_claim);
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
        "How are tokens sent?".into(),
        OPTS,
    )
    .await
    .unwrap()
    .await
    .unwrap();

    let (status, _) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/revoke", f.project),
        Some(json!({"claim_id": f.claim})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        view.messages[0].text, "How are tokens sent?",
        "my words stay"
    );
    assert_eq!(view.messages[1].status, "withdrawn");
    assert!(view.messages[1].text.is_empty() && view.messages[1].reply.is_none());
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM chat_messages WHERE text LIKE '%Answer about%' OR reply::text LIKE '%Answer about%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        stored, 0,
        "revocation purges the stored text, not just hides it"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_reply_resting_on_a_source_i_can_no_longer_read_is_hidden_not_deleted() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "When do tokens expire?")
        .await
        .unwrap();
    let (m, _) = model(cite_commit);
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
        "When do JWT tokens expire?".into(),
        OPTS,
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let slack_only = SourceScope {
        tenant: f.ctx.tenant_id,
        project: f.project,
        principal: f.ctx.principal_id,
        sources: vec![f.slack_source],
        policy_epoch: 2,
    };
    let hidden = load_session(&pool, f.ctx, f.project, Some(slack_only), s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hidden.messages[1].status, "withdrawn");
    assert!(!serde_json::to_string(&hidden).unwrap().contains("one hour"));
    let visible = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(visible.messages[1].text, "Commit says one hour.");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn nobody_else_can_list_open_continue_or_delete_my_chats() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let mine = create_session(&pool, f.ctx, f.project, "private question")
        .await
        .unwrap();
    let other = PrincipalId::new();
    sqlx::query(
        "INSERT INTO principals (tenant_id,id,identity_ref,role,status,created_at,updated_at)
         VALUES ($1,$2,'local:other','member','active',NOW(),NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(other.as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    let them = RequestContext::new(f.ctx.tenant_id, other);

    assert!(list_sessions(&pool, them, f.project)
        .await
        .unwrap()
        .is_empty());
    assert!(load_session(&pool, them, f.project, None, mine.id)
        .await
        .unwrap()
        .is_none());
    let (m, _) = model(cite_claim);
    let continued = start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: them,
            project: f.project,
            scope: None,
        },
        mine.id,
        "hijack".into(),
        OPTS,
    )
    .await;
    assert!(
        matches!(continued, Err(ChatError::NotFound)),
        "{continued:?}"
    );
    assert!(!delete_session(&pool, them, f.project, mine.id)
        .await
        .unwrap());
    assert!(load_session(&pool, f.ctx, f.project, None, mine.id)
        .await
        .unwrap()
        .is_some());

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn an_interrupted_turn_does_not_block_the_session() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "q").await.unwrap();
    let gate = Arc::new(Semaphore::new(0));
    let (m, _) = gated_model(cite_claim, Some(gate));
    // The turn never finishes: the process "dies" with it pending.
    let stuck = start_turn(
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
    stuck.abort();
    // Nothing has been heard from it for 11 minutes.
    sqlx::query(
        "UPDATE chat_messages SET created_at = NOW() - INTERVAL '11 minutes',
                updated_at = NOW() - INTERVAL '11 minutes'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.messages[1].status, "interrupted");
    let (m2, _) = model(cite_claim);
    start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m2, "fake".into()))).map(|(m, n)| (m, n, None)),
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
    .expect("an interrupted turn does not block the session")
    .await
    .unwrap();

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// A long reply was shown as stopped while it was still being written. A
/// reply still being composed was shown as "interrupted"
/// ten minutes after it was asked, however alive it was, and its finished
/// answer was then thrown away.
#[tokio::test]
async fn a_reply_still_being_composed_is_not_called_interrupted_however_long_it_takes() {
    std::env::set_var("KORESTRA_CHAT_HEARTBEAT_SECS", "1");
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "q").await.unwrap();
    let gate = Arc::new(Semaphore::new(0));
    let (m, _) = gated_model(cite_claim, Some(gate.clone()));
    let turn = start_turn(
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
        "A long question".into(),
        OPTS,
    )
    .await
    .unwrap();
    // Asked eleven minutes ago, and the process has been working on it since:
    // the turn's own heartbeat is the proof.
    sqlx::query("UPDATE chat_messages SET created_at = NOW() - INTERVAL '11 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.messages[1].status, "pending", "still being composed");

    // Even when its last word was long ago — until the heartbeat is heard.
    sqlx::query("UPDATE chat_messages SET updated_at = NOW() - INTERVAL '11 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        view.messages[1].status, "pending",
        "a live turn reports in, so it is not declared dead"
    );
    assert!(
        list_sessions(&pool, f.ctx, f.project).await.unwrap()[0].pending,
        "the chat still shows it is thinking"
    );

    // Finished, its answer is kept.
    gate.add_permits(100);
    turn.await.unwrap();
    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.messages[1].status, "complete");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn the_http_surface_creates_lists_opens_continues_and_deletes() {
    let f = fixture().await;
    let base = format!("/api/v1/projects/{}/chats", f.project);

    let (status, created) = call(
        &f.state,
        "POST",
        &base,
        Some(json!({"message": "How are tokens sent?"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let id = created["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["session"]["title"], "How are tokens sent?");

    let (status, listed) = call(&f.state, "GET", &base, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["sessions"][0]["id"], id.as_str());

    let (status, view) = call(&f.state, "GET", &format!("{base}/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let messages = view["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");

    let (status, body) = call(
        &f.state,
        "POST",
        &format!("{base}/{id}/messages"),
        Some(json!({"message": "why does ghp_abcdefghijklmnop fail?"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "message_contains_secret");

    let unknown = Uuid::new_v4();
    let (status, _) = call(&f.state, "GET", &format!("{base}/{unknown}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = call(&f.state, "DELETE", &format!("{base}/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&f.state, "GET", &format!("{base}/{id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let left: Value = call(&f.state, "GET", &base, None).await.1;
    assert!(left["sessions"].as_array().unwrap().is_empty());

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn progress_is_visible_while_a_reply_is_composed() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "How are tokens sent?")
        .await
        .unwrap();
    // One permit: the first model call (a tool request) goes through, the
    // second waits — so the turn is caught mid-way.
    let gate = Arc::new(Semaphore::new(1));
    let (m, _) = gated_model(cite_claim, Some(gate.clone()));
    let handle = start_turn(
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
    let mut progress = Value::Null;
    for _ in 0..200 {
        let view = load_session(&pool, f.ctx, f.project, None, s.id)
            .await
            .unwrap()
            .unwrap();
        if let Some(p) = view.messages[1]
            .reply
            .as_ref()
            .map(|r| r["progress"].clone())
        {
            if p.as_array().is_some_and(|a| !a.is_empty()) {
                assert_eq!(view.messages[1].status, "pending");
                progress = p;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(progress[0]["tool"], "search_memory", "{progress}");
    assert_eq!(progress[0]["outcome"], "1 memory item");
    gate.add_permits(1);
    handle.await.unwrap();
    let done = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.messages[1].status, "complete");
    assert_eq!(
        done.messages[1].reply.as_ref().unwrap()["steps"][0]["tool"],
        "search_memory"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
