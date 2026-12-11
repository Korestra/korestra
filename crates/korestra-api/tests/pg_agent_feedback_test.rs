// SPDX-License-Identifier: Apache-2.0
//! The project agent:
//! - at the end of a run it can ask for what it lacked (access to a repository
//!   or a Jira project) or suggest tools to add;
//! - a project that runs for long keeps growing its references, context and
//!   data;
//! - a project learns by itself how to answer, how its agent should run and
//!   what to keep, from the questions people ask and the project's data.
//!
//! A scripted model drives the real loop, tools and ledger; a stand-in answers
//! for the providers.

use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::chat::{chat_turn, ChatInput};
use korestra_api::project_agent::{run_project_agent, AgentRunReport, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn options(max_steps: usize) -> RunOptions {
    RunOptions {
        trigger: "manual",
        instruction: None,
        max_steps,
        auto_publish: true,
        shared: false,
        notifier: None,
        compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
        fresh_start: false,
        web: None,
    }
}

async fn run(f: &Fixture, svc: &korestra_model::ModelService, opts: RunOptions) -> AgentRunReport {
    let live = FakeLive::default();
    run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        opts,
    )
    .await
    .unwrap()
}

async fn folder_link(f: &Fixture) {
    sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind,
                                    page_id, label, created_at)
         VALUES ($1, $2, $3, 'https://acme.atlassian.net/wiki/spaces/ENG/folder/77',
                 'confluence', 'ENG', 'confluence_folder', '77', 'Confluence folder 77 in space ENG',
                 NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(Uuid::new_v4())
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

fn results_of(prompt: &str, tool: &str) -> Vec<Value> {
    tool_results(prompt)
        .into_iter()
        .filter(|r| r["tool"] == tool)
        .map(|r| r["result"].clone())
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Feedback for the owner
// ---------------------------------------------------------------------------

fn gives_feedback(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "give_feedback", "args": {"kind": "access", "target": "acme/billing",
                "text": "Need access to the acme/billing repository: the refund code lives there."}},
            {"tool": "give_feedback", "args": {"kind": "access", "target": "acme/billing",
                "text": "Need access to the  acme/billing repository: the refund code lives there. "}},
            {"tool": "give_feedback", "args": {"kind": "tool",
                "text": "A tool to list Confluence page attachments would help: the specs are PDFs."}},
            {"tool": "give_feedback", "args": {"kind": "wishes", "text": "nothing"}}
        ])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

fn gives_six(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!((1..=6)
            .map(|i| json!({"tool": "give_feedback",
                            "args": {"kind": "other", "text": format!("Suggestion number {i}")}}))
            .collect::<Vec<_>>())),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

async fn feedback(f: &Fixture) -> Vec<Value> {
    let (status, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/agent/feedback", f.project.as_uuid()),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    body["feedback"].as_array().cloned().unwrap_or_default()
}

/// A long piece of feedback with paragraphs and a list, as an agent writes
/// when it explains what it could not cover.
fn long_feedback() -> String {
    let mut t = String::from(
        "Need access to the whole acme/billing repository.\n\nWhy:\n- refunds\n- ledger\n\n",
    );
    for i in 1..=120 {
        t.push_str(&format!(
            "Detail {i}: the reconciliation job reads table {i}. "
        ));
    }
    t.push_str("END-OF-FEEDBACK-MARKER");
    t
}

fn gives_long_feedback(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "give_feedback",
                           "args": {"kind": "access", "text": long_feedback()}}])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

/// An agent's feedback is stored whole; the page shows a few lines with a
/// button to show more. It was once cut at 600 characters, its paragraphs run
/// together.
#[tokio::test]
async fn feedback_is_stored_in_full_with_its_paragraphs_but_the_next_run_is_told_a_short_line() {
    let f = fixture().await;
    let (svc, _) = model(gives_long_feedback);
    run(&f, &svc, options(4)).await;
    let items = feedback(&f).await;
    assert_eq!(items.len(), 1, "{items:?}");
    let text = items[0]["text"].as_str().unwrap();
    assert!(
        text.ends_with("END-OF-FEEDBACK-MARKER"),
        "the end is kept: …{}",
        &text[text.len().saturating_sub(80)..]
    );
    assert!(
        text.starts_with("Need access to the whole acme/billing repository.\n\nWhy:\n- refunds"),
        "{text:.120}"
    );
    assert_eq!(text.len(), long_feedback().len(), "every character");

    // The same text again is the same feedback (counted, not repeated).
    let (svc, prompts) = model(gives_long_feedback);
    run(&f, &svc, options(4)).await;
    let items = feedback(&f).await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["times"], 2);
    // What the next run is told stays short: the full text is for the owner.
    let first = prompts.lock().unwrap()[0].clone();
    assert!(
        first.contains("Need access to the whole acme/billing repository"),
        "told"
    );
    assert!(
        !first.contains("END-OF-FEEDBACK-MARKER"),
        "not the whole text"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn the_agent_tells_the_owner_what_access_and_tools_it_needs_without_repeating_itself() {
    let f = fixture().await;
    let (svc, prompts) = model(gives_feedback);
    let report = run(&f, &svc, options(4)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let first = prompts.lock().unwrap()[1].clone();
    let given = results_of(&first, "give_feedback");
    assert_eq!(given.len(), 4, "{given:?}");
    assert_eq!(given[0]["recorded"], true, "{given:?}");
    assert_eq!(
        given[1]["times"], 2,
        "the same feedback is counted: {given:?}"
    );
    assert!(
        given[3]["error"].as_str().unwrap_or("").contains("kind"),
        "{given:?}"
    );

    let list = feedback(&f).await;
    assert_eq!(list.len(), 2, "{list:?}");
    let access = list.iter().find(|x| x["kind"] == "access").unwrap();
    assert_eq!(access["target"], "acme/billing");
    assert_eq!(access["times"], 2);
    assert_eq!(access["status"], "open");
    assert!(access["text"]
        .as_str()
        .unwrap()
        .starts_with("Need access to the acme/billing repository"));

    // The next run is told what it asked for already, and asking again
    // counts it again.
    let (svc, prompts) = model(gives_feedback);
    run(&f, &svc, options(4)).await;
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("FEEDBACK YOU GAVE BEFORE"), "{prompt}");
    assert!(prompt.contains("acme/billing repository"), "{prompt}");
    let list = feedback(&f).await;
    assert_eq!(list.len(), 2);
    let access = list.iter().find(|x| x["kind"] == "access").unwrap();
    assert_eq!(access["times"], 4);

    // The owner marks it done; given again later, it is new feedback.
    let id = access["id"].as_str().unwrap().to_string();
    let (status, body) = call(
        &f.state,
        "POST",
        &format!(
            "/api/v1/projects/{}/agent/feedback/{id}",
            f.project.as_uuid()
        ),
        Some(json!({"status": "done"})),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let (status, body) = call(
        &f.state,
        "POST",
        &format!(
            "/api/v1/projects/{}/agent/feedback/{id}",
            f.project.as_uuid()
        ),
        Some(json!({"status": "approved"})),
    )
    .await;
    assert_eq!(status.as_u16(), 422, "{body}");
    let (svc, prompts) = model(gives_feedback);
    run(&f, &svc, options(4)).await;
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(
        !prompt.contains("acme/billing repository"),
        "done feedback is not listed as open: {prompt}"
    );
    let list = feedback(&f).await;
    assert_eq!(list.len(), 3, "{list:?}");
    assert_eq!(
        list.iter()
            .filter(|x| x["kind"] == "access" && x["status"] == "open")
            .count(),
        1
    );

    // At most five a run.
    let (svc, prompts) = model(gives_six);
    run(&f, &svc, options(3)).await;
    let first = prompts.lock().unwrap()[1].clone();
    let given = results_of(&first, "give_feedback");
    assert_eq!(given.iter().filter(|g| g["recorded"] == true).count(), 5);
    assert!(given[5]["error"].as_str().unwrap_or("").contains("5"));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// 2. More coverage: batches, more calls a step, and runs that continue
// ---------------------------------------------------------------------------

fn reads_eight_then_proposes_a_batch(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!((0..8)
            .map(|_| json!({"tool": "confluence_read_page", "args": {"id": "78"}}))
            .collect::<Vec<_>>())),
        1 => {
            let page = id_with(prompt, "FOLDER-PAGE-MARKER").unwrap_or_default();
            tools(json!([{"tool": "propose_memory", "args": {"statements": [
                {"statement": "Refunds are reconciled nightly.",
                 "subject": "refunds", "predicate": "reconciliation schedule", "value": "nightly",
                 "kind": "requirement",
                 "evidence": [{"id": page, "quote": "refunds are reconciled nightly"}]},
                {"statement": "Refund reconciliation reads the bank file.",
                 "subject": "refund reconciliation", "predicate": "input", "value": "the bank file",
                 "kind": "requirement",
                 "evidence": [{"id": page, "quote": "from the bank file"}]}
            ]}}]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "more to read", "more": true}}])),
    }
}

fn finishes(_: &str) -> String {
    tools(json!([{"tool": "finish", "args": {"summary": "all covered"}}]))
}

fn never_finishes(_: &str) -> String {
    tools(json!([{"tool": "search_memory", "args": {"query": "refunds"}}]))
}

async fn backlog(f: &Fixture, run: Uuid) -> bool {
    sqlx::query_scalar("SELECT backlog FROM agent_runs WHERE id = $1")
        .bind(run)
        .fetch_one(&f.pg.pool)
        .await
        .unwrap()
}

/// The run kept something (what a run that reads a real source does).
async fn headway(f: &Fixture, run: Uuid) {
    sqlx::query("UPDATE agent_runs SET references_stored = 1 WHERE id = $1")
        .bind(run)
        .execute(&f.pg.pool)
        .await
        .unwrap();
}

async fn continuing(f: &Fixture, limit: usize) -> bool {
    korestra_api::agent_worker::continuing_projects(&f.pg.pool, *f.ctx.tenant_id.as_uuid(), limit)
        .await
        .unwrap()
        .iter()
        .any(|(p, _)| p == f.project.as_uuid())
}

#[tokio::test]
async fn a_run_reads_more_per_step_proposes_in_batches_and_continues_a_backlog() {
    let f = fixture().await;
    folder_link(&f).await;
    let (svc, prompts) = model(reads_eight_then_proposes_a_batch);
    let report = run(&f, &svc, options(5)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let second = prompts.lock().unwrap()[1].clone();
    assert_eq!(
        results_of(&second, "confluence_read_page").len(),
        8,
        "eight calls in one step"
    );
    assert_eq!(report.proposals, 2, "{report:?}");
    // The run is told what is already kept, and the defaults read deep.
    let first = prompts.lock().unwrap()[0].clone();
    assert!(first.contains("ALREADY KEPT"), "{first}");
    const { assert!(korestra_api::project_agent::DEFAULT_MAX_STEPS >= 150) };

    // "more": the worker continues it at once.
    assert!(backlog(&f, report.id).await);
    assert!(continuing(&f, 10).await);
    let mut opts = options(3);
    opts.trigger = "continue";
    let (svc, _) = model(finishes);
    let next = run(&f, &svc, opts).await;
    assert!(!backlog(&f, next.id).await, "finished without more");
    assert!(!continuing(&f, 10).await);

    // A run that stops at its limit has more to read too — but one that
    // kept, proposed and set aside nothing is not run again at once (an empty
    // project ran four times in two minutes).
    let (svc, _) = model(never_finishes);
    let stopped = run(&f, &svc, options(2)).await;
    assert_eq!(stopped.status, "stopped");
    assert!(backlog(&f, stopped.id).await);
    assert!(
        !continuing(&f, 10).await,
        "no headway: it waits for its schedule"
    );
    headway(&f, stopped.id).await;
    assert!(continuing(&f, 10).await, "it kept something: continued");
    // …but not beyond the number of runs in a row allowed.
    for _ in 0..2 {
        let mut opts = options(2);
        opts.trigger = "continue";
        let (svc, _) = model(never_finishes);
        let r = run(&f, &svc, opts).await;
        headway(&f, r.id).await;
    }
    assert!(continuing(&f, 3).await, "two continued so far");
    let mut opts = options(2);
    opts.trigger = "continue";
    let (svc, _) = model(never_finishes);
    let r = run(&f, &svc, opts).await;
    headway(&f, r.id).await;
    assert!(
        !continuing(&f, 3).await,
        "three in a row: waits for its schedule"
    );
    assert!(!continuing(&f, 0).await, "0 turns continuation off");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// 3. What the project learns by itself
// ---------------------------------------------------------------------------

async fn asked(f: &Fixture, question: &str) {
    let session = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO chat_sessions (tenant_id, project_id, id, principal_id, title, created_at,
                                    updated_at)
         VALUES ($1, $2, $3, $4, $5, NOW(), NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(session)
    .bind(f.ctx.principal_id.as_uuid())
    .bind(question)
    .execute(&f.pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO chat_messages (tenant_id, project_id, session_id, seq, role, status, text,
                                    created_at, updated_at)
         VALUES ($1, $2, $3, 1, 'user', 'complete', $4, NOW(), NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(session)
    .bind(question)
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

fn learns(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "learn", "args": {
            "answering": "ANSWER-GUIDE: deployment questions are answered from the runbook page.",
            "collecting": "COLLECT-GUIDE: people ask about deployments; keep every runbook page."}}])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "learned"}}])),
    }
}

fn greets(_: &str) -> String {
    "Hello! Ask me anything about the project.".into()
}

async fn learned(f: &Fixture) -> Value {
    let (status, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/agent/learned", f.project.as_uuid()),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    body
}

#[tokio::test]
async fn the_project_learns_how_to_answer_and_what_to_keep_from_the_questions_people_ask() {
    let f = fixture().await;
    asked(&f, "How do we deploy the payments service to production?").await;
    asked(&f, "What are the steps to deploy payments to production?").await;

    let (svc, prompts) = model(learns);
    let report = run(&f, &svc, options(3)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let first = prompts.lock().unwrap()[0].clone();
    assert!(first.contains("QUESTIONS PEOPLE ASK"), "{first}");
    // The two wordings of one question are one line, asked twice.
    assert!(first.contains("- asked 2×"), "{first}");
    assert!(first.contains("to production?"), "{first}");

    let got = learned(&f).await;
    assert!(got["answering"].as_str().unwrap().contains("ANSWER-GUIDE"));
    assert!(got["collecting"]
        .as_str()
        .unwrap()
        .contains("COLLECT-GUIDE"));
    assert_eq!(got["run"], report.id.to_string());

    // The next run reads what it learned about collecting…
    let (svc, prompts) = model(finishes);
    run(&f, &svc, options(2)).await;
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("COLLECT-GUIDE"), "{prompt}");
    assert!(prompt.contains("LEARNED"), "{prompt}");

    // …and chat reads what it learned about answering.
    let (svc, prompts) = model(greets);
    chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &ChatInput {
            message: "hi".into(),
            history: vec![],
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("ANSWER-GUIDE"), "{prompt}");
    assert!(!prompt.contains("COLLECT-GUIDE"), "{prompt}");

    // The owner edits or clears it.
    let (status, body) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{}/agent/learned", f.project.as_uuid()),
        Some(json!({"answering": "", "collecting": "OWNER-EDIT: keep release notes."})),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let got = learned(&f).await;
    assert_eq!(got["answering"], "");
    assert_eq!(got["collecting"], "OWNER-EDIT: keep release notes.");
    let (status, _) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{}/agent/learned", f.project.as_uuid()),
        Some(json!({"answering": "x".repeat(6_001), "collecting": ""})),
    )
    .await;
    assert_eq!(status.as_u16(), 422);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
