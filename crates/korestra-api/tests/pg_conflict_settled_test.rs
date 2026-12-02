// SPDX-License-Identifier: Apache-2.0
//! A conflict the owner has not answered can be settled by a newer source:
//! when a later run finds the decision (in a Slack message, say), the conflict
//! is marked settled by that source and the owner is told once.
//!
//! A scripted model drives the real agent loop, tools, ledger and inbox; a
//! stand-in answers for Confluence. What is held:
//! - the agent is shown the open conflicts and may settle one only from an
//!   item it read, quoted exactly, that the conflict does not already cite;
//! - the settled conflict leaves the questions and is shown once, with the
//!   source, and the owner is notified;
//! - the owner can reopen it: memory goes back to what it was and the
//!   question is theirs again, and the agent no longer offers to settle it.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::notify::{NotificationMessage, Notifier};
use korestra_api::project_agent::{run_project_agent, AgentRunReport, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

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

fn options() -> RunOptions {
    RunOptions {
        trigger: "manual",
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

async fn run(
    f: &Fixture,
    live: &FakeLive,
    respond: fn(&str) -> String,
) -> (AgentRunReport, Vec<String>) {
    let (svc, prompts) = model(respond);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(),
    )
    .await
    .unwrap();
    let all = prompts.lock().unwrap().clone();
    (report, all)
}

/// Run 1: memory says refunds are reconciled nightly.
fn seed(prompt: &str) -> String {
    match id_with(prompt, "FOLDER-PAGE-MARKER") {
        None => tools(json!([{"tool": "confluence_read_page", "args": {"id": "78"}}])),
        Some(page) => tools(json!([
            {"tool": "propose_memory", "args": {
                "statement": "Refunds are reconciled nightly.",
                "subject": "Refunds", "predicate": "reconciliation schedule", "value": "nightly",
                "evidence": [{"id": page, "quote": "refunds are reconciled nightly from the bank file"}]}},
            {"tool": "finish", "args": {"summary": "seeded"}}
        ])),
    }
}

/// Run 2: a draft says hourly — a conflict the owner does not answer.
fn disagree(prompt: &str) -> String {
    match id_with(prompt, "OLD-HOURLY-MARKER") {
        None => tools(json!([{"tool": "confluence_read_page", "args": {"id": "80"}}])),
        Some(page) => tools(json!([
            {"tool": "propose_memory", "args": {
                "statement": "Refunds are reconciled hourly.",
                "subject": "Refunds", "predicate": "reconciliation schedule", "value": "hourly",
                "evidence": [{"id": page, "quote": "refunds are reconciled hourly by the finance job"}]}},
            {"tool": "finish", "args": {"summary": "found a disagreement"}}
        ])),
    }
}

/// Run 3: a later decision settles it.
fn settle(prompt: &str) -> String {
    if prompt.contains("\"settled\"") {
        return tools(json!([{"tool": "finish", "args": {"summary": "settled C1"}}]));
    }
    match (
        id_with(prompt, "SETTLE-MARKER"),
        id_with(prompt, "OLD-HOURLY-MARKER"),
    ) {
        (Some(decision), Some(_draft)) => tools(json!([
            // Not an answer: refused.
            {"tool": "settle_conflict", "args": {"conflict": "C1", "answer": "maybe",
                "evidence": [{"id": decision, "quote": "Final decision: refunds are reconciled hourly from now on"}],
                "why": "unsure"}},
            // A quote the page does not contain: refused.
            {"tool": "settle_conflict", "args": {"conflict": "C1", "answer": "new",
                "evidence": [{"id": decision, "quote": "refunds are reconciled every hour, signed off"}],
                "why": "made up"}},
            {"tool": "settle_conflict", "args": {"conflict": "C1", "answer": "new",
                "evidence": [{"id": decision, "quote": "Final decision: refunds are reconciled hourly from now on"}],
                "why": "a later decision says hourly"}}
        ])),
        _ => tools(json!([
            {"tool": "confluence_read_page", "args": {"id": "79"}},
            {"tool": "confluence_read_page", "args": {"id": "80"}}
        ])),
    }
}

fn done(_: &str) -> String {
    tools(json!([{"tool": "finish", "args": {"summary": "nothing new"}}]))
}

async fn current_statements(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT h.statement FROM claim_history h
          WHERE h.tenant_id = $1 AND h.project_id = $2 AND h.review_status = 'approved'
            AND h.lifecycle = 'current' AND h.statement LIKE 'Refunds%'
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

async fn inbox(f: &Fixture) -> Value {
    let (status, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/review/inbox", f.project.as_uuid()),
        None,
    )
    .await;
    assert!(status.is_success(), "{body}");
    body
}

#[derive(Default)]
struct Captured(Mutex<Vec<NotificationMessage>>);

impl Notifier for Captured {
    fn channel(&self) -> &'static str {
        "desktop"
    }
    fn deliver(&self, message: &NotificationMessage) -> Result<(), String> {
        self.0.lock().unwrap().push(message.clone());
        Ok(())
    }
}

#[tokio::test]
async fn a_newer_source_settles_an_unanswered_conflict_and_the_owner_can_reopen_it() {
    let f = fixture().await;
    folder_link(&f).await;
    let live = FakeLive::default();

    let (r1, _) = run(&f, &live, seed).await;
    assert_eq!(r1.published, 1, "{r1:?}");
    let (r2, _) = run(&f, &live, disagree).await;
    assert_eq!(r2.conflicts, 1, "{r2:?}");
    assert_eq!(inbox(&f).await["conflicts"].as_array().unwrap().len(), 1);
    // The owner is told about the conflict, and does not answer it.
    let notifier = Arc::new(Captured::default());
    korestra_api::notify::notify_project(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
        notifier.as_ref(),
    )
    .await
    .unwrap();

    let (r3, prompts) = run(&f, &live, settle).await;
    assert_eq!(r3.status, "done", "{r3:?}");
    // The agent was shown the open conflict.
    assert!(
        prompts[0].contains("C1") && prompts[0].contains("Refunds are reconciled hourly."),
        "{}",
        prompts[0]
    );
    // It was refused twice, and told why.
    let told = prompts.join("\n");
    assert!(
        told.contains("answer must be new, recorded or both"),
        "the non-answer was refused"
    );
    assert!(told.contains("is not in"), "the made-up quote was refused");
    assert_eq!(r3.settled, 1, "{r3:?}");

    // Memory follows the newer source.
    assert_eq!(
        current_statements(&f).await,
        vec!["Refunds are reconciled hourly.".to_string()]
    );
    // The question is gone; it is shown once as settled, with the source.
    let after = inbox(&f).await;
    assert!(after["conflicts"].as_array().unwrap().is_empty(), "{after}");
    let settled = after["settled"].as_array().unwrap().clone();
    assert_eq!(settled.len(), 1, "{after}");
    assert_eq!(settled[0]["actions"], json!(["mark_read", "reopen"]));
    assert_eq!(settled[0]["settled_by"]["answer"], "new");
    assert!(
        settled[0]["settled_by"]["source"]
            .as_str()
            .unwrap()
            .contains("Refund decision"),
        "{}",
        settled[0]
    );
    assert!(settled[0]["settled_by"]["evidence"][0]["quote"]
        .as_str()
        .unwrap()
        .contains("Final decision"));

    // The owner is notified that it was settled.
    korestra_api::notify::notify_project(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
        notifier.as_ref(),
    )
    .await
    .unwrap();
    let last = notifier.0.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last.counts.settled, 1, "{last:?}");
    assert!(last.body.contains("settled by the agent"), "{}", last.body);

    // The owner disagrees: reopen.
    let (status, body) = call(
        &f.state,
        "POST",
        &format!(
            "/api/v1/projects/{}/review/submissions",
            f.project.as_uuid()
        ),
        Some(json!({"items": [{"proposal_id": settled[0]["id"],
                               "proposal_version": settled[0]["proposal_version"],
                               "action": "reopen"}]})),
    )
    .await;
    assert_eq!(status.as_u16(), 202, "{body}");
    let mut reopened = Value::Null;
    for _ in 0..100 {
        reopened = inbox(&f).await;
        if reopened["submission"]["status"] == "applied"
            && reopened["conflicts"]
                .as_array()
                .is_some_and(|c| !c.is_empty())
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        reopened["settled"].as_array().unwrap().is_empty(),
        "{reopened}"
    );
    let conflicts = reopened["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "{reopened}");
    assert!(conflicts[0]["reopened_at"].is_string(), "{reopened}");
    assert_eq!(
        current_statements(&f).await,
        vec!["Refunds are reconciled nightly.".to_string()],
        "memory is back to what it was"
    );

    // A reopened conflict is the owner's: the agent is not offered it.
    let (_, prompts) = run(&f, &live, done).await;
    assert!(!prompts[0].contains("C1:"), "{}", prompts[0]);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// One run: reads the runbook, the draft and the decision; its two
/// proposals conflict; the decision it already read settles that.
fn all_at_once(prompt: &str) -> String {
    if prompt.contains("already says this") || prompt.contains("queued as conflict C2") {
        return tools(json!([{"tool": "finish", "args": {"summary": "settled in the same run"}}]));
    }
    if prompt.contains("\"settled\"") {
        // What the decision says, proposed again: memory already says it now.
        let decision = id_with(prompt, "SETTLE-MARKER").unwrap_or_default();
        return tools(json!([{"tool": "propose_memory", "args": {
            "statement": "Refunds are reconciled hourly, as finally decided.",
            "subject": "Refunds", "predicate": "reconciliation schedule", "value": "hourly",
            "evidence": [{"id": decision, "quote": "Final decision: refunds are reconciled hourly from now on"}]}}]));
    }
    match (
        id_with(prompt, "FOLDER-PAGE-MARKER"),
        id_with(prompt, "OLD-HOURLY-MARKER"),
        id_with(prompt, "SETTLE-MARKER"),
    ) {
        (Some(runbook), Some(draft), Some(decision))
            if !prompt.contains("queued as conflict C1") =>
        {
            tools(json!([
                {"tool": "propose_memory", "args": {
                    "statement": "Refunds are reconciled nightly.",
                    "subject": "Refunds", "predicate": "reconciliation schedule", "value": "nightly",
                    "evidence": [{"id": runbook, "quote": "refunds are reconciled nightly from the bank file"}]}},
                {"tool": "propose_memory", "args": {
                    "statement": "Refunds are reconciled hourly.",
                    "subject": "Refunds", "predicate": "reconciliation schedule", "value": "hourly",
                    "evidence": [{"id": draft, "quote": "refunds are reconciled hourly by the finance job"}]}},
                {"tool": "store_reference", "args": {"id": decision, "why": "the decision"}}
            ]))
        }
        (_, _, Some(decision)) => tools(json!([
            {"tool": "settle_conflict", "args": {"conflict": "C1", "answer": "new",
                "evidence": [{"id": decision, "quote": "Final decision: refunds are reconciled hourly from now on"}],
                "why": "the decision page says hourly"}}
        ])),
        _ => tools(json!([
            {"tool": "confluence_read_page", "args": {"id": "78"}},
            {"tool": "confluence_read_page", "args": {"id": "80"}},
            {"tool": "confluence_read_page", "args": {"id": "79"}}
        ])),
    }
}

#[tokio::test]
async fn a_conflict_raised_in_a_run_can_be_settled_in_it_by_an_item_already_read() {
    let f = fixture().await;
    folder_link(&f).await;
    let live = FakeLive::default();
    let (report, prompts) = run(&f, &live, all_at_once).await;
    assert_eq!(report.status, "done", "{report:?}");
    assert!(
        prompts.join("\n").contains("queued as conflict C1"),
        "the agent was given the conflict's id"
    );
    assert_eq!(report.settled, 1, "{report:?}");
    // After it is settled, the refused statement no longer counts: the same
    // fact proposed again is recognised, not raised as a new conflict (seen
    // live: a stale view of what is recorded raised two false conflicts).
    let told = prompts.join("\n");
    assert!(
        told.contains("already says this"),
        "not a conflict any more"
    );
    assert!(!told.contains("queued as conflict C2"));
    assert_eq!(
        current_statements(&f).await,
        vec!["Refunds are reconciled hourly.".to_string()]
    );
    let after = inbox(&f).await;
    assert!(after["conflicts"].as_array().unwrap().is_empty(), "{after}");
    assert_eq!(after["settled"].as_array().unwrap().len(), 1, "{after}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// The model's conflict labels: a statement about hourly reconciliation
/// contradicts; anything else only adds detail.
fn labels(prompt: &str) -> String {
    let related: Vec<Value> = prompt
        .split("RELATED_DATA:")
        .nth(1)
        .and_then(|r| r.split("\n\nPAIRS_DATA:").next())
        .and_then(|r| serde_json::from_str(r).ok())
        .unwrap_or_default();
    let candidates: Vec<Value> = prompt
        .split("CANDIDATES_DATA:")
        .nth(1)
        .and_then(|s| s.split("RELATED_DATA:").next())
        .and_then(|r| serde_json::from_str(r.trim()).ok())
        .unwrap_or_default();
    let pairs: Vec<Value> = prompt
        .split("PAIRS_DATA:")
        .nth(1)
        .and_then(|p| serde_json::from_str(p.trim()).ok())
        .unwrap_or_default();
    let comparisons: Vec<Value> = pairs
        .iter()
        .map(|p| {
            let cand_stmt = candidates
                .iter()
                .find(|c| c["id"] == p["candidate_id"])
                .and_then(|c| c["statement"].as_str())
                .unwrap_or("");
            let statement = related
                .iter()
                .find(|r| r["id"] == p["related_id"])
                .and_then(|r| r["statement"].as_str())
                .unwrap_or("");
            let conflicts = statement.contains("hourly")
                || (cand_stmt == "Refunds are reconciled hourly." && statement.contains("nightly"));
            json!({"candidate_id": p["candidate_id"], "related_id": p["related_id"],
                   "relationship": if conflicts { "contradiction" } else { "elaboration" },
                   "scope_comparison": "", "time_comparison": "", "reason": "",
                   "missing_information": [], "reviewer_question": ""})
        })
        .collect();
    json!({"schema_version": "conflict-classification-v1", "comparisons": comparisons}).to_string()
}

/// Reads the runbook, the draft and the confirmation; its two proposals
/// conflict; the confirmation settles it for the recorded one; then a
/// related statement that disagrees only with the refused one is proposed.
fn confirm(prompt: &str) -> String {
    if prompt.contains("conflict-classification-v1") {
        return labels(prompt);
    }
    if prompt.contains("the hourly refund job was never switched on")
        && prompt.contains("\"outcome\"")
        && prompt.matches("\"settled\"").count() >= 1
        && (prompt.contains("queued: it goes") || prompt.contains("queued as conflict C2"))
    {
        return tools(json!([{"tool": "finish", "args": {"summary": "confirmed nightly"}}]));
    }
    let confirmation = id_with(prompt, "CONFIRM-MARKER");
    if prompt.contains("\"settled\"") {
        return tools(json!([{"tool": "propose_memory", "args": {
            "statement": "Refunds are not reconciled hourly: the hourly refund job was never switched on.",
            "subject": "Hourly refund job", "predicate": "state", "value": "never switched on",
            "evidence": [{"id": confirmation.unwrap_or_default(),
                          "quote": "the hourly job was never switched on"}]}}]));
    }
    match (
        id_with(prompt, "FOLDER-PAGE-MARKER"),
        id_with(prompt, "OLD-HOURLY-MARKER"),
        confirmation,
    ) {
        (Some(runbook), Some(draft), Some(_)) if !prompt.contains("queued as conflict C1") => {
            tools(json!([
                {"tool": "propose_memory", "args": {
                    "statement": "Refunds are reconciled nightly.",
                    "subject": "Refunds", "predicate": "reconciliation schedule", "value": "nightly",
                    "evidence": [{"id": runbook, "quote": "refunds are reconciled nightly from the bank file"}]}},
                {"tool": "propose_memory", "args": {
                    "statement": "Refunds are reconciled hourly.",
                    "subject": "Refunds", "predicate": "reconciliation schedule", "value": "hourly",
                    "evidence": [{"id": draft, "quote": "refunds are reconciled hourly by the finance job"}]}}
            ]))
        }
        (_, _, Some(confirmation)) => tools(json!([
            {"tool": "settle_conflict", "args": {"conflict": "C1", "answer": "recorded",
                "evidence": [{"id": confirmation, "quote": "Confirmed: refunds stay nightly"}],
                "why": "the job status page confirms nightly"}}
        ])),
        _ => tools(json!([
            {"tool": "confluence_read_page", "args": {"id": "78"}},
            {"tool": "confluence_read_page", "args": {"id": "80"}},
            {"tool": "confluence_read_page", "args": {"id": "81"}}
        ])),
    }
}

#[tokio::test]
async fn after_a_settlement_the_refused_statement_raises_no_new_conflict() {
    let f = fixture().await;
    folder_link(&f).await;
    let live = FakeLive::default();
    let (report, prompts) = run(&f, &live, confirm).await;
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.settled, 1, "{report:?}");
    let told = prompts.join("\n");
    assert!(
        !told.contains("queued as conflict C2"),
        "the refused statement still counted as proposed"
    );
    assert_eq!(
        current_statements(&f).await,
        vec![
            "Refunds are not reconciled hourly: the hourly refund job was never switched on."
                .to_string(),
            "Refunds are reconciled nightly.".to_string()
        ]
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// With 400+ open conflicts the agent once saw only C1–C20
/// and said "only 20 were listed". The rest are listed on request,
/// `list_open_conflicts` 20 at a time, each with a C number to settle.
fn page_through(prompt: &str) -> String {
    let asked = prompt.matches("\"tool\":\"list_open_conflicts\"").count();
    match asked {
        0 => tools(json!([{"tool": "list_open_conflicts", "args": {}}])),
        1 => tools(json!([{"tool": "list_open_conflicts", "args": {}}])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "paged"}}])),
    }
}

#[tokio::test]
async fn conflicts_beyond_the_first_twenty_are_listed_on_request() {
    let f = fixture().await;
    folder_link(&f).await;
    let live = FakeLive::default();
    run(&f, &live, seed).await;
    let (r2, _) = run(&f, &live, disagree).await;
    assert_eq!(r2.conflicts, 1, "{r2:?}");
    // 24 more open conflicts, copies of the one there is.
    sqlx::query(
        "INSERT INTO proposals (tenant_id, project_id, id, proposal_version, title, description,
                                status, owner_id, created_at, updated_at, payload)
         SELECT p.tenant_id, p.project_id, n.id, p.proposal_version, p.title, p.description,
                p.status, p.owner_id, p.created_at + (g || ' seconds')::interval, p.updated_at,
                jsonb_set(p.payload, '{id}', to_jsonb(n.id::text))
           FROM proposals p
           JOIN LATERAL (SELECT gen_random_uuid() AS id, g FROM generate_series(1, 24) g) n ON TRUE
          WHERE p.tenant_id = $1 AND p.project_id = $2 AND p.status = 'open'
            AND p.payload IS NOT NULL AND p.submission_id IS NULL",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .execute(&f.pg.pool)
    .await
    .unwrap();

    let (_, prompts) = run(&f, &live, page_through).await;
    let all = prompts.join("\n");
    assert!(all.contains("- C20:"), "the first twenty are listed");
    assert!(!all.contains("- C21:"), "no more than twenty up front");
    assert!(
        all.contains("more open conflict(s) are not listed here"),
        "the agent is told there are more"
    );
    assert!(
        all.contains("\"conflict\":\"C21\""),
        "the next page is numbered on"
    );
    assert!(
        all.contains("\"not_yet_listed\":0"),
        "and the last page says none remain"
    );
}

/// Run 3 when nothing written decides it: the agent judges.
fn judge(prompt: &str) -> String {
    if prompt.contains("\"settled\"") {
        return tools(json!([{"tool": "finish", "args": {"summary": "judged C1"}}]));
    }
    tools(
        json!([{"tool": "settle_conflict", "args": {"conflict": "C1", "answer": "recorded",
        "why": "the runbook owns the schedule; the hourly line is an unapproved draft"}}]),
    )
}

/// The model decides which side counts, so few conflicts are left for a person
/// to review. No item
/// decides it: the agent answers by which source counts, without new
/// evidence, and the owner can still reopen it.
#[tokio::test]
async fn the_agent_answers_a_conflict_nothing_written_decides() {
    let f = fixture().await;
    folder_link(&f).await;
    let live = FakeLive::default();
    run(&f, &live, seed).await;
    let (r2, _) = run(&f, &live, disagree).await;
    assert_eq!(r2.conflicts, 1, "{r2:?}");
    let (r3, _) = run(&f, &live, judge).await;
    assert_eq!(r3.settled, 1, "{r3:?}");
    assert_eq!(
        current_statements(&f).await,
        vec!["Refunds are reconciled nightly.".to_string()]
    );
    let after = inbox(&f).await;
    assert!(after["conflicts"].as_array().unwrap().is_empty(), "{after}");
    let settled = &after["settled"][0];
    assert!(
        settled["settled_by"]["source"]
            .as_str()
            .unwrap()
            .contains("judged"),
        "{settled}"
    );
    assert_eq!(settled["actions"], json!(["mark_read", "reopen"]));
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Run 3 when nothing written decides it, the other way: the new one counts.
fn judge_new(prompt: &str) -> String {
    if prompt.contains("\"settled\"") {
        return tools(json!([{"tool": "finish", "args": {"summary": "judged C1"}}]));
    }
    tools(
        json!([{"tool": "settle_conflict", "args": {"conflict": "C1", "answer": "new",
        "why": "the finance job is the newer source and owns the schedule"}}]),
    )
}

async fn submit_and_wait(f: &Fixture, items: Value) -> Value {
    let (status, body) = call(
        &f.state,
        "POST",
        &format!(
            "/api/v1/projects/{}/review/submissions",
            f.project.as_uuid()
        ),
        Some(json!({ "items": items })),
    )
    .await;
    assert_eq!(status.as_u16(), 202, "{body}");
    let mut seen = Value::Null;
    for _ in 0..100 {
        seen = inbox(f).await;
        if seen["submission"]["status"] == "applied" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    seen
}

/// Shared-mode e2e: the agent settled a conflict by judgement,
/// with the candidate's own quote; the owner reopened it and wrote the
/// correct statement. The reopened question had lost its only quote, and
/// the owner's statement was published with no evidence at all — which
/// shared mode never shows (`korestra_claim_in_scope`). Reopening takes back only
/// what settling added, and an owner-written statement cites the owner's own
/// words as a Korestra note.
#[tokio::test]
async fn a_reopened_judged_conflict_keeps_its_quote_and_the_owners_statement_is_cited() {
    let f = fixture().await;
    folder_link(&f).await;
    let live = FakeLive::default();
    run(&f, &live, seed).await;
    let (r2, _) = run(&f, &live, disagree).await;
    assert_eq!(r2.conflicts, 1, "{r2:?}");
    let (r3, _) = run(&f, &live, judge_new).await;
    assert_eq!(r3.settled, 1, "{r3:?}");
    let settled = inbox(&f).await["settled"][0].clone();
    assert_eq!(settled["settled_by"]["answer"], "new", "{settled}");

    let reopened = submit_and_wait(
        &f,
        json!([{"proposal_id": settled["id"], "proposal_version": settled["proposal_version"],
                "action": "reopen"}]),
    )
    .await;
    let question = reopened["conflicts"][0].clone();
    let quotes: Vec<String> = question["candidate"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["quote"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        quotes,
        vec!["refunds are reconciled hourly by the finance job".to_string()],
        "a reopened question keeps the quote it was raised with: {question}"
    );

    let owner_words = "Refunds are reconciled every two hours from November.";
    let after = submit_and_wait(
        &f,
        json!([{"proposal_id": question["id"], "proposal_version": question["proposal_version"],
                "action": "edit", "statement": owner_words}]),
    )
    .await;
    assert_eq!(after["submission"]["status"], "applied", "{after}");
    assert_eq!(current_statements(&f).await, vec![owner_words.to_string()]);
    let providers: Vec<String> = sqlx::query_scalar(
        "SELECT s.provider FROM evidence_links e
           JOIN claim_history h ON h.tenant_id = e.tenant_id AND h.project_id = e.project_id
                               AND h.claim_id = e.claim_id
           JOIN sources s ON s.tenant_id = e.tenant_id AND s.id = e.source_id
          WHERE h.tenant_id = $1 AND h.project_id = $2 AND h.statement = $3
          ORDER BY s.provider",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(owner_words)
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert!(
        providers
            .iter()
            .any(|p| p == korestra_storage::NOTES_PROVIDER),
        "the owner's statement cites the owner's own words (a {product_name} note): {providers:?}",
        product_name = korestra_domain::PRODUCT
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
