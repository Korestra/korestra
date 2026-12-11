// SPDX-License-Identifier: Apache-2.0
//! Chat can change what Korestra stored — on the person's click:
//! "If the
//! Chat gives wrong answers to user than user can suggest changes in chat
//! itself and that chat should be able to update memory or update information
//! in RAG … User should be also able to approve or reject a conflict or
//! provide his own point on a conflict from the Ask mode or chat. So, there
//! should be tools for everything."
//!
//! Held: a chat tool only proposes; nothing changes until the person applies
//! the action; applying runs the same code as Review and leaves history.

use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::chat::{chat_turn, ChatInput, ChatResponse};
use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const OLD: &str = "API clients must send the JWT in a `token` request header.";
const NEW: &str = "API clients send the JWT in the Authorization header.";

async fn ask(f: &Fixture, message: &str, respond: fn(&str) -> String) -> ChatResponse {
    let (svc, _) = model(respond);
    let live = FakeLive::default();
    chat_turn(
        turn(f, Some((&svc, "fake")), Some(&live), None),
        &ChatInput {
            message: message.into(),
            history: vec![],
            include_sources: true,
            include_pending: true,
        },
    )
    .await
    .unwrap()
}

async fn current(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT h.statement FROM claim_history h
          WHERE h.tenant_id = $1 AND h.project_id = $2 AND h.review_status = 'approved'
            AND h.lifecycle = 'current'
            AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                    WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                                      AND x.claim_id = h.claim_id)
          ORDER BY h.statement",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap()
}

async fn act(f: &Fixture, id: &str, what: &str) -> (u16, Value) {
    let (status, body) = call(
        &f.state,
        "POST",
        &format!(
            "/api/v1/projects/{}/chat-actions/{id}/{what}",
            f.project.as_uuid()
        ),
        Some(json!({})),
    )
    .await;
    (status.as_u16(), body)
}

fn corrector(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "search_memory", "args": {"query": "JWT header"}}])),
        1 => {
            let m = id_with(prompt, "token").unwrap_or_else(|| "M1".into());
            tools(json!([{"tool": "correct_memory", "args": {
                "memory": m, "statement": NEW,
                "why": "the owner says the header changed in the v2 API"}}]))
        }
        _ => answer(
            json!([{"text": "I have proposed the correction; apply it to change memory.",
                            "citation_ids": []}]),
        ),
    }
}

#[tokio::test]
async fn a_correction_in_chat_changes_memory_only_when_the_person_applies_it() {
    let f = fixture().await;
    assert_eq!(current(&f).await, vec![OLD.to_string()]);
    let reply = ask(
        &f,
        "That is wrong: clients now use the Authorization header.",
        corrector,
    )
    .await;
    assert_eq!(reply.actions.len(), 1, "{reply:?}");
    let action = &reply.actions[0];
    assert_eq!(action.kind, "correct_memory");
    assert_eq!(action.status, "proposed");
    assert!(
        action.summary.contains(OLD) && action.summary.contains(NEW),
        "{}",
        action.summary
    );
    // Proposed only: memory is as it was.
    assert_eq!(current(&f).await, vec![OLD.to_string()]);

    let (status, body) = act(&f, &action.id.to_string(), "apply").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "applied", "{body}");
    assert_eq!(
        current(&f).await,
        vec![NEW.to_string()],
        "the correction replaced it"
    );
    // History keeps the old statement, superseded.
    let superseded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM claim_history WHERE tenant_id = $1 AND project_id = $2
            AND statement = $3 AND lifecycle = 'superseded'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(OLD)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(superseded, 1);
    // The correction is a note in the references, with who and why, and the
    // new statement cites it.
    let note: String = sqlx::query_scalar(
        "SELECT body FROM reference_entries WHERE tenant_id = $1 AND project_id = $2
            AND body LIKE '%Authorization header%'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(note.contains("header changed in the v2 API"), "{note}");
    let cited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM evidence_links l JOIN claim_history h
            ON h.tenant_id = l.tenant_id AND h.project_id = l.project_id AND h.claim_id = l.claim_id
          WHERE l.tenant_id = $1 AND l.project_id = $2 AND h.statement = $3",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(NEW)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(cited >= 1, "the corrected statement cites the note");

    // Applied once only.
    let (status, body) = act(&f, &action.id.to_string(), "apply").await;
    assert_eq!(status, 409, "{body}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn noter(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "add_note", "args": {"text": "NOTE-MARKER: the staging bank file arrives at 02:00, not 03:00."}},
            {"tool": "add_memory", "args": {"statement": "Staging refunds are reconciled at 02:30.",
                                            "why": "the owner said so in chat"}},
            {"tool": "withdraw_memory", "args": {"memory": "M9", "why": "no such item"}}
        ])),
        _ => answer(json!([{"text": "Proposed a note and a statement.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn notes_and_new_statements_from_chat_wait_for_the_person_and_can_be_dismissed() {
    let f = fixture().await;
    let reply = ask(&f, "Remember: staging files arrive at 02:00.", noter).await;
    // The withdrawal named no memory item this chat has seen: not proposed.
    let kinds: Vec<&str> = reply.actions.iter().map(|a| a.kind.as_str()).collect();
    assert_eq!(kinds, vec!["add_note", "add_memory"], "{reply:?}");
    let note = reply.actions[0].id.to_string();
    let memory = reply.actions[1].id.to_string();

    let (status, body) = act(&f, &note, "apply").await;
    assert_eq!(status, 200, "{body}");
    let found: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM reference_entries WHERE tenant_id = $1 AND project_id = $2
            AND body LIKE '%NOTE-MARKER%'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(found, 1, "the note is in the references");

    let (status, body) = act(&f, &memory, "dismiss").await;
    assert_eq!(status, 200, "{body}");
    assert!(
        !current(&f).await.iter().any(|s| s.contains("02:30")),
        "dismissed"
    );
    let (status, _) = act(&f, &memory, "apply").await;
    assert_eq!(status, 409, "a dismissed action is not applied later");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// A conflict answered from chat.

async fn folder_link(f: &Fixture) {
    sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind,
                                    page_id, label, created_at)
         VALUES ($1, $2, $3, 'https://acme.atlassian.net/wiki/spaces/ENG/folder/77',
                 'confluence', 'ENG', 'confluence_folder', '77', 'Confluence folder 77', NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(Uuid::new_v4())
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

/// One agent run leaves a conflict: nightly (runbook) vs hourly (draft).
fn disagree(prompt: &str) -> String {
    match (
        id_with(prompt, "FOLDER-PAGE-MARKER"),
        id_with(prompt, "OLD-HOURLY-MARKER"),
    ) {
        (Some(runbook), Some(draft)) if !prompt.contains("queued as conflict") => tools(json!([
            {"tool": "propose_memory", "args": {
                "statement": "Refunds are reconciled nightly.",
                "subject": "Refunds", "predicate": "reconciliation schedule", "value": "nightly",
                "evidence": [{"id": runbook, "quote": "refunds are reconciled nightly from the bank file"}]}},
            {"tool": "propose_memory", "args": {
                "statement": "Refunds are reconciled hourly.",
                "subject": "Refunds", "predicate": "reconciliation schedule", "value": "hourly",
                "evidence": [{"id": draft, "quote": "refunds are reconciled hourly by the finance job"}]}}
        ])),
        (Some(_), Some(_)) => tools(json!([{"tool": "finish", "args": {"summary": "conflict"}}])),
        _ => tools(json!([
            {"tool": "confluence_read_page", "args": {"id": "78"}},
            {"tool": "confluence_read_page", "args": {"id": "80"}}
        ])),
    }
}

fn judge(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "list_conflicts", "args": {}}])),
        1 => tools(json!([{"tool": "answer_conflict", "args": {
            "conflict": "C1", "answer": "edit",
            "statement": "Refunds are reconciled nightly; the hourly job was only a draft."}}])),
        _ => answer(json!([{"text": "Proposed your answer to the conflict.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn a_conflict_can_be_answered_from_chat_on_the_persons_click() {
    let f = fixture().await;
    folder_link(&f).await;
    let (svc, _) = model(disagree);
    let live = FakeLive::default();
    let run = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        RunOptions {
            max_steps: 5,
            ..RunOptions::from_env("manual", false)
        },
    )
    .await
    .unwrap();
    assert_eq!(run.conflicts, 1, "{run:?}");

    let reply = ask(&f, "The draft is not real; refunds stay nightly.", judge).await;
    assert_eq!(reply.actions.len(), 1, "{reply:?}");
    assert_eq!(reply.actions[0].kind, "answer_conflict");
    assert!(
        reply.actions[0].summary.contains("hourly"),
        "{}",
        reply.actions[0].summary
    );
    let (status, body) = act(&f, &reply.actions[0].id.to_string(), "apply").await;
    assert_eq!(status, 200, "{body}");
    // Applied through a review submission: wait for it.
    let mut statements = vec![];
    for _ in 0..100 {
        statements = current(&f).await;
        if statements.iter().any(|s| s.contains("only a draft")) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        statements
            .iter()
            .any(|s| s == "Refunds are reconciled nightly; the hourly job was only a draft."),
        "{statements:?}"
    );
    assert!(!statements
        .iter()
        .any(|s| s == "Refunds are reconciled hourly."));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Chat resolves conflicts from what the person says:
/// a conflict is found by what it is about, not only among the oldest 30.
fn finds_by_topic(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "list_conflicts", "args": {"query": "payroll salaries"}},
            {"tool": "list_conflicts", "args": {"query": "refund reconciliation"}}
        ])),
        1 => tools(
            json!([{"tool": "answer_conflict", "args": {"conflict": "C1", "answer": "reject"}}]),
        ),
        _ => {
            answer(json!([{"text": "Proposed keeping the recorded schedule.", "citation_ids": []}]))
        }
    }
}

#[tokio::test]
async fn chat_finds_a_conflict_by_what_it_is_about() {
    let f = fixture().await;
    folder_link(&f).await;
    let (svc, _) = model(disagree);
    let live = FakeLive::default();
    run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        RunOptions {
            max_steps: 5,
            ..RunOptions::from_env("manual", false)
        },
    )
    .await
    .unwrap();
    let reply = ask(
        &f,
        "Which refund schedule is right? Keep the recorded one.",
        finds_by_topic,
    )
    .await;
    let outcomes: Vec<&str> = reply.steps.iter().map(|s| s.outcome.as_str()).collect();
    assert!(outcomes[0].starts_with("0 open conflicts"), "{outcomes:?}");
    assert!(outcomes[1].starts_with("1 open conflict"), "{outcomes:?}");
    assert_eq!(reply.actions.len(), 1, "{reply:?}");
    assert_eq!(reply.actions[0].kind, "answer_conflict");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
