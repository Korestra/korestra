// SPDX-License-Identifier: Apache-2.0
//! A file given for the next project-agent run only.
//!
//! A file given as evidence or context for the next scheduled agent run is
//! removed after that run.

use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const SENTENCE: &str =
    "The night-shift reactor holds 40 percent spare capacity. NEXT-RUN-FILE-7741.";

fn options(trigger: &'static str) -> RunOptions {
    RunOptions {
        trigger,
        instruction: None,
        max_steps: 6,
        auto_publish: false,
        shared: false,
        notifier: None,
        compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
        fresh_start: false,
        web: None,
    }
}

fn finish(_: &str) -> String {
    tools(json!([{"tool": "finish", "args": {"summary": "done"}}]))
}

static CHAIN_STEPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn chain_model(prompt: &str) -> String {
    if prompt.contains("TOOL_RESULTS_DATA:") || !prompt.contains("CHAIN-FILE-3390") {
        return finish(prompt);
    }
    if CHAIN_STEPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
        return tools(json!([
            {"tool": "propose_memory", "args": {
                "statement": "A spare tank is reserved for the night shift.",
                "kind": "decision",
                "evidence": [{"id": "N1", "quote": "The spare tank is reserved for the night shift."}]
            }},
            {"tool": "finish", "args": {"summary": "more of the sources", "more": true}}
        ]));
    }
    finish(prompt)
}

async fn run_with(
    f: &Fixture,
    svc: &korestra_model::ModelService,
    opts: RunOptions,
) -> korestra_api::project_agent::AgentRunReport {
    run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: svc,
            model_name: "fake",
            live: Some(&FakeLive::default()),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        opts,
    )
    .await
    .unwrap()
}

fn encode(text: &str) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, text.as_bytes())
}

async fn post_file(f: &Fixture, role: &str, text: &str, name: &str) -> (u16, Value) {
    let (status, body) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/agent/next-files", f.project.as_uuid()),
        Some(json!({
            "filename": name,
            "media_type": "text/plain",
            "content_base64": encode(text),
            "role": role,
            "note": "for the next run"
        })),
    )
    .await;
    (status.as_u16(), body)
}

async fn listed(f: &Fixture) -> Value {
    let (status, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/agent/next-files", f.project.as_uuid()),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    body
}

async fn bytes_present(f: &Fixture, id: Uuid) -> bool {
    sqlx::query_scalar(
        "SELECT bytes IS NOT NULL FROM agent_next_files WHERE tenant_id = $1 AND id = $2",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(id)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_file_for_the_next_run_is_read_once_and_then_removed() {
    let f = fixture().await;
    let project = *f.project.as_uuid();

    let (status, body) = post_file(&f, "evidence", SENTENCE, "shift.txt").await;
    assert_eq!(status, 201, "{body}");
    let id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(body["role"], "evidence");
    assert_eq!(body["status"], "waiting");
    assert!(bytes_present(&f, id).await);

    // A conflict check is not the scheduled agent: it neither sees the
    // file nor removes it.
    let (svc, prompts) = model(finish);
    let verify = run_with(&f, &svc, options("verify")).await;
    assert_eq!(verify.status, "done", "{verify:?}");
    assert!(
        !prompts.lock().unwrap()[0].contains("NEXT-RUN-FILE-7741"),
        "a conflict check must not be given the file"
    );
    assert!(bytes_present(&f, id).await, "still waiting");

    // A run that fails keeps the file for the next one.
    let (broken, _) = model(|_| "not json at all {".into());
    let failed = run_with(&f, &broken, options("manual")).await;
    assert_eq!(failed.status, "failed", "{failed:?}");
    assert!(bytes_present(&f, id).await, "a failed run keeps the file");

    // The next run that ends is given the file, may quote it, and then the
    // bytes are gone.
    let (svc, prompts) = model(|prompt| {
        if prompt.contains("TOOL_RESULTS_DATA:") || !prompt.contains("NEXT-RUN-FILE-7741") {
            return finish(prompt);
        }
        tools(json!([{
            "tool": "propose_memory",
            "args": {
                "statement": "The night shift keeps spare reactor capacity.",
                "kind": "decision",
                "evidence": [{"id": "N1", "quote": SENTENCE}]
            }
        }]))
    });
    let done = run_with(&f, &svc, options("schedule")).await;
    assert_eq!(done.status, "done", "{done:?}");
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("NEXT-RUN-FILE-7741"), "{prompt}");
    assert!(prompt.contains("evidence"), "{prompt}");
    assert!(prompt.contains("N1"), "{prompt}");
    assert!(!bytes_present(&f, id).await, "bytes removed after the run");
    let row: (String, Option<chrono::DateTime<chrono::Utc>>) = sqlx::query_as(
        "SELECT text, removed_at FROM agent_next_files WHERE tenant_id = $1 AND id = $2",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(id)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(row.0.is_empty(), "extracted text removed");
    assert!(row.1.is_some(), "marked removed");
    let steps: Vec<(String, String)> =
        sqlx::query_as("SELECT tool, outcome FROM agent_steps WHERE run_id = $1 ORDER BY n")
            .bind(done.id)
            .fetch_all(&f.pg.pool)
            .await
            .unwrap();
    let quote: String = sqlx::query_scalar(
        "SELECT COALESCE(string_agg(payload::text, ' '), '') FROM proposals
          WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(project)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(
        quote.contains("NEXT-RUN-FILE-7741"),
        "the quote stays in the proposal after the file is gone: {quote}\nsteps: {steps:?}"
    );

    let (status, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{project}/agent/next-files/{id}"),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 410, "{body}");

    // The run after that does not see it.
    let (svc, prompts) = model(finish);
    run_with(&f, &svc, options("schedule")).await;
    assert!(
        !prompts.lock().unwrap()[0].contains("NEXT-RUN-FILE-7741"),
        "not on the following run"
    );

    // Context is for the run, not a source that can be quoted.
    let (status, body) = post_file(
        &f,
        "context",
        "Read the reactor log before the other sources. CONTEXT-ONLY-8812.",
        "how.txt",
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (svc, prompts) = model(|prompt| {
        if prompt.contains("TOOL_RESULTS_DATA:") {
            return finish(prompt);
        }
        tools(json!([{
            "tool": "propose_memory",
            "args": {
                "statement": "The reactor log is read first.",
                "kind": "decision",
                "evidence": [{"id": "N1", "quote": "Read the reactor log before the other sources."}]
            }
        }]))
    });
    let ctx_run = run_with(&f, &svc, options("manual")).await;
    assert_eq!(ctx_run.status, "done", "{ctx_run:?}");
    let seen = prompts.lock().unwrap().join("\n");
    assert!(
        seen.contains("not a source") || seen.contains("context for this run"),
        "{seen}"
    );
    assert!(seen.contains("CONTEXT-ONLY-8812"), "{seen}");

    // The owner can take a waiting file back before the run.
    let (status, body) =
        post_file(&f, "evidence", "Temporary note TEMP-FILE-2200.", "temp.txt").await;
    assert_eq!(status, 201, "{body}");
    let temp: Uuid = body["id"].as_str().unwrap().parse().unwrap();
    let (status, body) = call(
        &f.state,
        "DELETE",
        &format!("/api/v1/projects/{project}/agent/next-files/{temp}"),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let (svc, prompts) = model(finish);
    run_with(&f, &svc, options("manual")).await;
    assert!(!prompts.lock().unwrap()[0].contains("TEMP-FILE-2200"));

    // A run that still has more to read keeps the file for its continuation.
    // The run after that chain does not see it.
    let (status, body) = post_file(
        &f,
        "evidence",
        "The spare tank is reserved for the night shift. CHAIN-FILE-3390.",
        "chain.txt",
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let chain: Uuid = body["id"].as_str().unwrap().parse().unwrap();
    CHAIN_STEPS.store(0, std::sync::atomic::Ordering::SeqCst);
    let (svc, prompts) = model(chain_model);
    let first = run_with(&f, &svc, options("schedule")).await;
    assert_eq!(first.status, "done", "{first:?}");
    assert!(first.backlog, "the run asked to continue");
    assert!(bytes_present(&f, chain).await, "kept for the continuation");
    let continued = run_with(&f, &svc, options("continue")).await;
    assert_eq!(continued.status, "done", "{continued:?}");
    let continued_prompt = prompts
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|p| !p.contains("TOOL_RESULTS_DATA:"))
        .cloned()
        .unwrap_or_default();
    assert!(
        continued_prompt.contains("CHAIN-FILE-3390"),
        "the continuation still has the file: {continued_prompt}"
    );
    assert!(
        !bytes_present(&f, chain).await,
        "removed when the chain ends"
    );

    // A bad role is refused and stores nothing.
    let before = listed(&f).await["files"].as_array().unwrap().len();
    let (status, body) = post_file(&f, "memory", "nope", "nope.txt").await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(listed(&f).await["files"].as_array().unwrap().len(), before);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
