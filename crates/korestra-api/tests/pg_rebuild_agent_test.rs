// SPDX-License-Identifier: Apache-2.0
//! Rebuild memory, agent-driven:
//! "a button …
//! to withdraw and rewrite memory that will wipe out project memory and start
//! from fresh by reading from RAG and also from live sources."
//!
//! What is held:
//! - nothing is withdrawn when it cannot be rebuilt (no model), or while a
//!   run holds the project;
//! - every current statement gets a withdrawn history version (earlier
//!   versions stay), the references are cleared, open items are closed;
//! - the agent runs afresh — told to start from nothing, without the notes
//!   of earlier runs — and what it proposes becomes memory by the usual
//!   rules; what a person rejected stays rejected;
//! - the memory document starts from nothing; the rebuild is recorded.

use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

use korestra_api::project_agent::RunOptions;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const NEW: &str = "Tokens travel in the token header.";
const REJECTED: &str = "Invoices are printed in blue.";

fn opts() -> RunOptions {
    RunOptions {
        trigger: "rebuild",
        instruction: None,
        max_steps: 6,
        auto_publish: true,
        shared: false,
        notifier: None,
        compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
        fresh_start: false,
        web: None,
    }
}

fn rebuilder(prompt: &str) -> String {
    if !prompt.contains("CONFLUENCE-LIVE-MARKER") {
        return tools(json!([{"tool": "confluence_read_page", "args": {"id": "123"}}]));
    }
    // What the tools answered, not the tool guide (which names a CI status
    // "queued").
    let answered = serde_json::to_string(&tool_results(prompt)).unwrap_or_default();
    if !answered.contains("queued") && !answered.contains("not proposed") {
        let page = id_with(prompt, "CONFLUENCE-LIVE-MARKER").unwrap_or_default();
        return tools(json!([
            {"tool": "propose_memory", "args": {
                "statement": NEW, "subject": "tokens", "predicate": "transport", "value": "token header",
                "kind": "decision",
                "evidence": [{"id": page, "quote": "tokens travel in the token header"}]}},
            {"tool": "propose_memory", "args": {
                "statement": REJECTED, "subject": "invoices", "predicate": "colour", "value": "blue",
                "evidence": [{"id": page, "quote": "tokens travel in the token header"}]}}
        ]));
    }
    tools(json!([{"tool": "finish", "args": {"summary": "rebuilt"}}]))
}

async fn reject(f: &Fixture, statement: &str) {
    let project = f.project.as_uuid();
    let (status, created) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{project}/proposals"),
        Some(json!({
            "project_id": project, "title": statement, "relationship": "new",
            "candidate": {"subject":"invoices","predicate":"colour","object_value":"blue",
                          "statement":statement,"kind":"decision","modality":"asserted",
                          "evidence":[]},
            "neighbor": {"subject":"","predicate":"","object_value":null,"statement":"",
                         "kind":"","modality":"","evidence":[]},
            "missing_information": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap();
    let (status, body) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{project}/proposals/{id}/resolve"),
        Some(json!({"proposal_version": 1, "decision": "reject"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn current_statements(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT h.statement FROM claim_history h
          WHERE h.tenant_id = $1 AND h.project_id = $2
            AND h.review_status = 'approved' AND h.lifecycle = 'current'
            AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                    WHERE x.claim_id = h.claim_id)
          ORDER BY h.statement",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn rebuild_withdraws_memory_clears_the_references_and_runs_the_agent_afresh() {
    let f = fixture().await;
    let (tenant, project) = (*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    let before = current_statements(&f).await;
    assert_eq!(
        before.len(),
        1,
        "the fixture's approved statement: {before:?}"
    );
    reject(&f, REJECTED).await;
    // References kept earlier (the fixture's items), and notes an earlier
    // run left.
    let kept_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_kept WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(kept_before > 0);
    korestra_api::reference_index::index_all(&f.pg.pool, &f.state.evidence, tenant, project)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO agent_runs (tenant_id, project_id, id, trigger, status, search_mode, notes,
                                 started_by, started_at, finished_at)
         VALUES ($1, $2, $3, 'schedule', 'done', 'links', 'OLD-NOTES-MARKER', $4, NOW(), NOW())",
    )
    .bind(tenant)
    .bind(project)
    .bind(Uuid::new_v4())
    .bind(f.ctx.principal_id.as_uuid())
    .execute(&f.pg.pool)
    .await
    .unwrap();

    // No model: refused, nothing withdrawn.
    let uri = format!("/api/v1/projects/{project}/memory/rebuild");
    let (status, body) = call(&f.state, "POST", &uri, Some(json!({}))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(current_statements(&f).await, before);

    let (svc, prompts) = model(rebuilder);
    let live = FakeLive::default();
    let report = korestra_api::rebuild::rebuild_memory(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project,
        },
        opts(),
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.statements_withdrawn, 1, "{report:?}");
    assert_eq!(report.references_cleared as i64, kept_before, "{report:?}");
    assert_eq!(report.published, 1, "{report:?}");
    assert!(report.agent_run.is_some());

    assert_eq!(
        current_statements(&f).await,
        vec![NEW.to_string()],
        "memory is what the agent found now; a rejection stays in force"
    );
    let (lifecycle, support): (String, String) = sqlx::query_as(
        "SELECT lifecycle, support FROM claim_history WHERE tenant_id = $1 AND project_id = $2
            AND claim_id = $3 ORDER BY claim_version DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(project)
    .bind(f.claim)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(
        (lifecycle.as_str(), support.as_str()),
        ("deprecated", "withdrawn")
    );

    // The earlier reference is gone; the page the agent read is the only one.
    let kept: Vec<Uuid> = sqlx::query_scalar(
        "SELECT revision_id FROM agent_kept WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(kept.len(), 1);
    assert_ne!(kept[0], f.slack_rev);

    // Told to start from nothing, without the notes of earlier runs.
    let first = prompts.lock().unwrap()[0].clone();
    assert!(first.contains("start from nothing"), "{first}");
    assert!(!first.contains("OLD-NOTES-MARKER"), "{first}");

    let placeholder: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM memory_documents WHERE tenant_id = $1 AND project_id = $2
            AND content LIKE '%being rebuilt%'",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(placeholder, 1);
    let (_, shown) = call(&f.state, "GET", &uri, None).await;
    assert_eq!(shown["last"]["status"], "done", "{shown}");
    assert_eq!(shown["last"]["references_cleared"], kept_before, "{shown}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn nothing_is_withdrawn_while_a_run_holds_the_project() {
    let f = fixture().await;
    let project = *f.project.as_uuid();
    let before = current_statements(&f).await;
    let key = korestra_api::pipeline::project_lock_key(project);
    let mut holder = f.pg.pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1, $2)")
        .bind(key.0)
        .bind(key.1)
        .execute(&mut *holder)
        .await
        .unwrap();
    let (svc, _) = model(rebuilder);
    let refused = korestra_api::rebuild::rebuild_memory(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: None,
            context: f.ctx,
            project,
        },
        opts(),
    )
    .await;
    assert!(
        matches!(refused, Err(korestra_api::rebuild::RebuildError::Busy(_))),
        "{refused:?}"
    );
    assert_eq!(current_statements(&f).await, before);
    drop(holder);
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
