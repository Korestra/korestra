// SPDX-License-Identifier: Apache-2.0
//! The project agent: the model is given tools and decides what to find,
//! where to search, what to keep as a reference and what to propose for
//! memory; when its conversation outgrows the context window, it is compacted.
//!
//! A scripted model drives the real loop, tools and ledger; a stand-in
//! answers for the providers. What is held:
//! - only what the agent keeps becomes a reference, stored exactly as read,
//!   with who and when;
//! - memory is proposed with verbatim quotes (a made-up quote is refused)
//!   and published by the shared rules;
//! - an item set aside (a project item that can be ignored) is recorded with
//!   its reason and not kept;
//! - the agent compacts when it decides to, and must when its window is full;
//!   if it does not, or the provider says "too long", the harness compacts;
//! - its notes reach its next run, with when it last ran;
//! - every step is recorded.

use serde_json::json;
use uuid::Uuid;

use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const MAX_STEPS: usize = 10;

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

/// Which step this is: the last notice says how many calls are left.
fn step_of(prompt: &str) -> usize {
    let left = prompt
        .rsplit("NOTICE:")
        .next()
        .and_then(|n| {
            n.split_whitespace()
                .zip(n.split_whitespace().skip(1))
                .find(|(_, next)| *next == "model")
                .and_then(|(num, _)| num.parse::<usize>().ok())
        })
        .unwrap_or(MAX_STEPS);
    MAX_STEPS - left
}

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

fn researcher(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([
            {"tool": "confluence_search", "args": {"query": "refunds"}},
            {"tool": "confluence_read_page", "args": {"id": "78"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}}
        ])),
        1 => {
            let page = id_with(prompt, "FOLDER-PAGE-MARKER").unwrap_or_default();
            let issue = id_with(prompt, "JIRA-LIVE-MARKER").unwrap_or_default();
            tools(json!([
                {"tool": "store_reference", "args": {"id": page, "why": "the refund runbook"}},
                {"tool": "propose_memory", "args": {
                    "statement": "Refunds are reconciled nightly from the bank file.",
                    "subject": "refunds", "predicate": "reconciliation", "value": "nightly",
                    "kind": "requirement",
                    "evidence": [{"id": page, "quote": "refunds are reconciled nightly from the bank file"}]}},
                {"tool": "propose_memory", "args": {
                    "statement": "Refunds are reconciled every hour.",
                    "subject": "refunds", "predicate": "frequency", "value": "hourly",
                    "evidence": [{"id": page, "quote": "refunds are reconciled every hour"}]}},
                {"tool": "set_aside", "args": {"id": issue, "reason": "archived: the old token expiry rule"}}
            ]))
        }
        2 => tools(json!([
            {"tool": "save_notes", "args": {"text": "covered folder 77; next: look at Slack"}},
            {"tool": "compact", "args": {"summary": "Read the refund runbook; proposed nightly reconciliation."}}
        ])),
        _ => tools(
            json!([{"tool": "finish", "args": {"summary": "kept the runbook, proposed one statement"}}]),
        ),
    }
}

async fn count(f: &Fixture, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .fetch_one(&f.pg.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_agent_decides_what_to_keep_what_becomes_memory_and_what_to_ignore() {
    let f = fixture().await;
    folder_link(&f).await;
    let (svc, prompts) = model(researcher);
    let live = FakeLive::default();
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(MAX_STEPS),
    )
    .await
    .unwrap();

    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.references_stored, 1, "{report:?}");
    assert_eq!(
        report.proposals, 1,
        "the made-up quote is refused: {report:?}"
    );
    assert_eq!(report.published, 1, "{report:?}");
    assert_eq!(report.set_aside, 1, "{report:?}");
    assert_eq!(report.compactions, 1, "{report:?}");
    assert_eq!(report.summary, "kept the runbook, proposed one statement");

    // The made-up quote was refused, and the model was told why.
    let all = prompts.lock().unwrap().clone();
    assert!(
        all.iter()
            .any(|p| p.contains("is not in") && p.contains("exactly as written")),
        "the refusal reached the model"
    );
    // The search stayed inside the linked folder.
    assert!(
        live.called()
            .iter()
            .any(|c| c.starts_with("confluence_find") && c.contains("roots=77")),
        "{:?}",
        live.called()
    );

    // Memory: published, citing the page as stored.
    let statements: Vec<String> = sqlx::query_scalar(
        "SELECT h.statement FROM claim_history h
          WHERE h.tenant_id = $1 AND h.project_id = $2 AND h.review_status = 'approved'
            AND h.lifecycle = 'current'
            AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                    WHERE x.claim_id = h.claim_id)
          ORDER BY h.statement",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert!(
        statements
            .iter()
            .any(|s| s == "Refunds are reconciled nightly from the bank file."),
        "{statements:?}"
    );

    // The reference: stored as read, with who and when, and searchable.
    assert_eq!(
        count(
            &f,
            "SELECT count(*) FROM agent_kept k JOIN source_revisions r ON r.id = k.revision_id
              WHERE k.tenant_id = $1 AND k.project_id = $2 AND r.metadata->>'stored_by' = 'agent'"
        )
        .await,
        1
    );
    let entry: String = sqlx::query_scalar(
        "SELECT e.body FROM reference_entries e
          WHERE e.tenant_id = $1 AND e.project_id = $2 AND e.entry_kind = 'content'
            AND e.body LIKE '%Refund runbook%'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(
        entry.contains("Refund runbook") && entry.contains("last edited by Olive Owner"),
        "{entry}"
    );
    // The issue it set aside is not kept, and is recorded with its reason.
    let aside: String = sqlx::query_scalar(
        "SELECT reason FROM item_relevance WHERE tenant_id = $1 AND project_id = $2
            AND verdict = 'not_relevant'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(aside.contains("token expiry"), "{aside}");

    // Every step is recorded; the run with its notes.
    assert!(
        count(
            &f,
            "SELECT count(*) FROM agent_steps WHERE tenant_id = $1 AND project_id = $2"
        )
        .await
            >= 10
    );
    let (status, notes): (String, String) = sqlx::query_as(
        "SELECT status, notes FROM agent_runs WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(status, "done");
    assert_eq!(notes, "covered folder 77; next: look at Slack");

    // The next run starts from those notes and from when this one ran.
    let (svc2, prompts2) =
        model(|_| tools(json!([{"tool": "finish", "args": {"summary": "nothing new"}}])));
    run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc2,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(3),
    )
    .await
    .unwrap();
    let first = prompts2.lock().unwrap()[0].clone();
    assert!(first.contains("Your last run started"), "{first}");
    assert!(
        first.contains("covered folder 77; next: look at Slack"),
        "{first}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_full_context_must_be_compacted_before_anything_else() {
    let f = fixture().await;
    // Compaction required from the first step (the default is 90 % of the
    // window; a test cannot fill a real one).
    let (svc, prompts) = model(|prompt| {
        if prompt.contains("NOTES FROM EARLIER IN THIS RUN") {
            tools(json!([{"tool": "finish", "args": {"summary": "compacted, then done"}}]))
        } else if prompt.contains("call compact first") {
            tools(json!([{"tool": "compact", "args": {"summary": "nothing yet"}}]))
        } else {
            tools(json!([{"tool": "search_memory", "args": {"query": "tokens"}}]))
        }
    });
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: None,
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        RunOptions {
            compact_at: 0,
            ..options(6)
        },
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.compactions, 1, "{report:?}");
    let all = prompts.lock().unwrap().clone();
    assert!(
        all.iter().any(|p| p.contains("Call compact now")),
        "the agent was told to compact"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

async fn compaction_steps(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT outcome FROM agent_steps WHERE tenant_id = $1 AND project_id = $2
            AND kind = 'compact' ORDER BY n",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_model_that_ignores_the_compact_notice_is_compacted_by_the_harness() {
    let f = fixture().await;
    // Required from the first step; this model never calls compact.
    let (svc, prompts) = model(|prompt| {
        if prompt.contains("compacted automatically") {
            tools(json!([{"tool": "finish", "args": {"summary": "went on after compaction"}}]))
        } else {
            tools(json!([
                {"tool": "save_notes", "args": {"text": "tokens are read from the header"}},
                {"tool": "search_memory", "args": {"query": "tokens"}}
            ]))
        }
    });
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: None,
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        RunOptions {
            compact_at: 0,
            ..options(6)
        },
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.compactions, 1, "{report:?}");
    let steps = compaction_steps(&f).await;
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert!(steps[0].contains("automatically"), "{steps:?}");
    // What the model sees after it: the rules and the harness's summary,
    // which keeps the agent's notes and what it did.
    let all = prompts.lock().unwrap().clone();
    let after = all
        .iter()
        .find(|p| p.contains("compacted automatically"))
        .expect("the model was told");
    assert!(after.contains("tokens are read from the header"), "{after}");
    assert!(after.contains("search_memory"), "{after}");
    assert!(!after.contains(RESULTS_MESSAGE), "{after}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// A tool-results message in the flattened conversation (the rules mention
/// the marker too, so the marker alone is not enough).
const RESULTS_MESSAGE: &str = "USER:\nTOOL_RESULTS_DATA";

/// Says "too long" to any conversation carrying tool results.
struct TooLong {
    prompts: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl korestra_model::Provider for TooLong {
    fn model_id(&self) -> String {
        "too-long-fake".into()
    }
    async fn complete(
        &self,
        prompt: String,
    ) -> Result<korestra_model::ProviderResponse, korestra_model::ProviderFailure> {
        self.prompts.lock().unwrap().push(prompt.clone());
        if prompt.contains(RESULTS_MESSAGE) {
            return Err(korestra_model::ProviderFailure::ContextTooLong(
                "maximum context length exceeded".into(),
            ));
        }
        let text = if prompt.contains("compacted automatically") {
            tools(json!([{"tool": "finish", "args": {"summary": "fits again"}}]))
        } else {
            tools(json!([{"tool": "search_memory", "args": {"query": "tokens"}}]))
        };
        Ok(korestra_model::ProviderResponse {
            text,
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn a_provider_too_long_answer_compacts_at_once() {
    let f = fixture().await;
    let prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let svc = korestra_model::ModelService::new(
        Box::new(TooLong {
            prompts: prompts.clone(),
        }),
        u64::MAX,
    );
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: None,
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(5),
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.summary, "fits again");
    assert_eq!(report.compactions, 1, "{report:?}");
    // One "too long", then compacted: not asked again with the same text.
    let refused = prompts
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.contains(RESULTS_MESSAGE))
        .count();
    assert_eq!(refused, 1, "compacted after the first refusal");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Twice a reply that is not JSON, then a readable one once told why.
fn garbled(prompt: &str) -> String {
    if prompt.contains("could not be read") && prompt.matches("could not be read").count() >= 2 {
        tools(json!([{"tool": "finish", "args": {"summary": "read after the notice"}}]))
    } else {
        "{\"type\":\"tool_calls\" \"calls\": []}".into()
    }
}

#[tokio::test]
async fn an_unreadable_reply_is_explained_to_the_model_and_the_run_goes_on() {
    let f = fixture().await;
    let (svc, prompts) = model(garbled);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: None,
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(6),
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.summary, "read after the notice");
    let last = prompts.lock().unwrap().last().cloned().unwrap();
    assert!(last.contains("Call your tools again"), "{last}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// A model with nothing left to call sends an empty list (seen in a run
/// with an instruction: "the model's reply was not readable: empty tool
/// call list" five times, then a failed run).
fn nothing_to_call(_prompt: &str) -> String {
    tools(json!([]))
}

#[tokio::test]
async fn a_model_with_nothing_left_to_call_ends_the_run_as_done() {
    let f = fixture().await;
    let (svc, prompts) = model(nothing_to_call);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: None,
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        RunOptions {
            instruction: Some(korestra_api::project_agent::VERIFY_INSTRUCTION.into()),
            ..options(6)
        },
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert!(
        report.summary.contains("nothing more to call"),
        "{report:?}"
    );
    assert_eq!(report.model_calls, 2, "told once, then ended: {report:?}");
    let last = prompts.lock().unwrap().last().cloned().unwrap();
    assert!(last.contains("call finish"), "{last}");
    assert!(!last.contains("could not be read"), "{last}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Each call costs 20 000 (a stand-in's count), whatever it says.
struct Costly {
    prompts: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl korestra_model::Provider for Costly {
    fn model_id(&self) -> String {
        "costly-fake".into()
    }
    async fn complete(
        &self,
        prompt: String,
    ) -> Result<korestra_model::ProviderResponse, korestra_model::ProviderFailure> {
        self.prompts.lock().unwrap().push(prompt);
        Ok(korestra_model::ProviderResponse {
            text: tools(json!([{"tool": "search_memory", "args": {"query": "tokens"}}])),
            cost_micros: 20_000,
            total_tokens: Some(200),
            usage: Default::default(),
        })
    }
}

/// "budget exhausted: required 30000 micros, remaining 0" after 88 calls on a
/// very large project: a run that reaches a token budget
/// stops at once and says which setting it was — not three "model failures".
#[tokio::test]
async fn a_run_that_reaches_its_token_budget_stops_at_once_and_says_so() {
    let f = fixture().await;
    let prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let svc = korestra_model::ModelService::new(
        Box::new(Costly {
            prompts: prompts.clone(),
        }),
        45_000,
    );
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: None,
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(10),
    )
    .await
    .unwrap();
    assert_eq!(report.status, "stopped", "{report:?}");
    let error = report.error.clone().unwrap_or_default();
    assert!(error.contains("LLM_TOKEN_BUDGET"), "{error}");
    // One call fits the 45 000; the next is refused before it is sent, once
    // (the run used to retry it three times as "model failures").
    assert_eq!(prompts.lock().unwrap().len(), 1);
    assert_eq!(report.model_calls, 2, "{report:?}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// The model writes a credential shape into its own tool call (a search for
/// "Bearer …"). Seen live: "model call failed:
/// secret-shaped content found in evidence; refuse egress (data-policy C3)"
/// on every call after it, until the run failed — the whole conversation is
/// sent each call and the gateway refuses it if any message looks like a
/// credential. The harness withholds the line instead, and the run goes on.
fn bearer_search(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([
            {"tool": "search_memory", "args": {"query": "Authorization: Bearer eyJhbGciOi"}},
            {"tool": "save_notes", "args": {"text": "searched how clients authenticate"}}
        ])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "looked up authentication"}}])),
    }
}

#[tokio::test]
async fn a_credential_shape_in_the_conversation_is_withheld_not_a_failed_run() {
    let f = fixture().await;
    let (svc, prompts) = model(bearer_search);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: None,
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(MAX_STEPS),
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.summary, "looked up authentication");
    let prompts = prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2, "no call was refused: {report:?}");
    let second = &prompts[1];
    assert!(!second.contains("eyJhbGciOi"), "the credential was sent");
    assert!(second.contains("withheld"), "{second}");
    assert!(
        second.contains("searched how clients authenticate"),
        "the rest of the reply is kept: {second}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// A quote is checked against what the read showed the model, not only the
/// record behind it (an agent once failed `propose_memory` again and again
/// with "the quote is not in L… exactly as written"): the page's title line
/// above its text, a file's line numbers, typographic quotes, and a commit
/// read whole and then listed. A quote that is not there says where it
/// stops matching, in the item's own words.
fn quoter(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([
            {"tool": "confluence_read_page", "args": {"id": "78"}},
            {"tool": "github_read_file", "args": {"repo": "acme/api", "path": "auth/token.js"}},
            {"tool": "github_read_commit", "args": {"repo": "acme/api", "sha": "c0ffee123456"}}
        ])),
        1 => tools(json!([{"tool": "github_recent_commits", "args": {"repo": "acme/api"}}])),
        2 => {
            let page = id_with(prompt, "FOLDER-PAGE-MARKER").unwrap_or_default();
            let file = id_with(prompt, "jsonwebtoken").unwrap_or_default();
            let commit = id_with(prompt, "Regional desks").unwrap_or_default();
            tools(json!([
                {"tool": "propose_memory", "args": {
                    "statement": "The refund runbook says refunds are reconciled nightly.",
                    "subject": "refund runbook", "predicate": "says", "value": "nightly",
                    "evidence": [{"id": page, "quote": "Refund runbook\n\nFOLDER-PAGE-MARKER refunds are reconciled nightly"}]}},
                {"tool": "propose_memory", "args": {
                    "statement": "Tokens are signed with jsonwebtoken.",
                    "subject": "tokens", "predicate": "signed with", "value": "jsonwebtoken",
                    "evidence": [{"id": file, "quote": "   1| const jwt = require(\u{2018}jsonwebtoken\u{2019})"}]}},
                {"tool": "propose_memory", "args": {
                    "statement": "Regional desks own bulk enquiries.",
                    "subject": "bulk enquiries", "predicate": "owned by", "value": "regional desks",
                    "evidence": [{"id": commit, "quote": "Regional desks own bulk enquiries."}]}},
                {"tool": "propose_memory", "args": {
                    "statement": "Refunds are reconciled weekly from the bank file.",
                    "subject": "refunds", "predicate": "cadence", "value": "weekly",
                    "evidence": [{"id": page, "quote": "FOLDER-PAGE-MARKER refunds are reconciled weekly from the bank file"}]}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "quoted what was read"}}])),
    }
}

#[tokio::test]
async fn a_quote_is_checked_against_what_the_read_showed_and_a_miss_says_where() {
    let f = fixture().await;
    let (svc, prompts) = model(quoter);
    let live = FakeLive::default();
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(MAX_STEPS),
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(
        report.proposals, 3,
        "the three quotes from the reads are accepted, the made-up one is not: {report:?}"
    );

    // Stored as the item says it, character for character.
    let quotes: Vec<String> =
        sqlx::query_scalar("SELECT quote FROM evidence_links WHERE tenant_id = $1 ORDER BY quote")
            .bind(f.ctx.tenant_id.as_uuid())
            .fetch_all(&f.pg.pool)
            .await
            .unwrap();
    assert!(
        quotes.contains(&"const jwt = require('jsonwebtoken')".to_string()),
        "the file's own words, without line numbers or curly quotes: {quotes:?}"
    );
    assert!(
        quotes.contains(&"Regional desks own bulk enquiries.".to_string()),
        "{quotes:?}"
    );

    // The miss names where it stops matching, in the item's words.
    let all = prompts.lock().unwrap().clone();
    let refusal = all
        .iter()
        .find_map(|p| {
            p.find("exactly as written")
                .map(|i| p[i..p.len().min(i + 400)].to_string())
        })
        .expect("the refusal reached the model");
    assert!(
        refusal.contains("there the item goes on")
            && refusal.contains("nightly from the bank file")
            && refusal.contains("but the quote goes on")
            && !refusal.contains("fileFOLDER"),
        "{refusal}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// An agent's run shows its thinking and output too. What the model reasoned before each step, and anything it wrote
/// that was not a tool call, are steps of the run like its tool calls.
fn thinker(prompt: &str) -> String {
    match prompt.matches("NOTICE:").count() {
        0 | 1 => format!(
            "<think>The refund rule is probably on page 78, so I read it first.</think>{}",
            tools(json!([{"tool": "confluence_read_page", "args": {"id": "78"}}]))
        ),
        2 => "I have read the runbook and there is nothing else to do.".into(),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "read the runbook"}}])),
    }
}

#[tokio::test]
async fn the_agents_thinking_and_its_prose_are_steps_of_the_run() {
    let f = fixture().await;
    let (svc, _) = model(thinker);
    let live = FakeLive::default();
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(MAX_STEPS),
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    let steps: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, detail FROM agent_steps WHERE tenant_id = $1 AND project_id = $2 ORDER BY n",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert!(
        steps.iter().any(|(k, d)| k == "thinking"
            && d == "The refund rule is probably on page 78, so I read it first."),
        "{steps:?}"
    );
    assert!(
        steps.iter().any(|(k, d)| k == "reply"
            && d == "I have read the runbook and there is nothing else to do."),
        "{steps:?}"
    );
    let thinking = steps.iter().position(|(k, _)| k == "thinking").unwrap();
    let read = steps
        .iter()
        .position(|(k, d)| k == "tool" && d.contains("78"))
        .unwrap();
    assert!(
        thinking < read,
        "the thinking comes before the calls it led to: {steps:?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Reads a long file part after part, then finishes.
fn long_reader(prompt: &str) -> String {
    let n = prompt.matches("TOOL_RESULTS_DATA").count();
    if n >= 10 {
        return tools(json!([{"tool": "finish", "args": {"summary": "read the service"}}]));
    }
    tools(json!([{"tool": "github_read_file",
                  "args": {"repo": "acme/api", "path": "big/service.go", "offset": (n * 200) % 900}}]))
}

/// Old reads are not needed many steps later and cost on
/// every call. Past the mark (here 60 % of a small window) the harness clears
/// older tool results at once — no compaction, no model call — and the run
/// goes on with their ids.
#[tokio::test]
async fn older_tool_results_are_cleared_by_the_harness_and_the_run_goes_on() {
    let f = fixture().await;
    let (svc, prompts) = model(long_reader);
    let svc = svc.with_context_window(40_000);
    let live = FakeLive::default();
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(14),
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.compactions, 0, "cleared, not compacted: {report:?}");
    let outcomes: Vec<String> = sqlx::query_scalar(
        "SELECT outcome FROM agent_steps WHERE tenant_id = $1 AND project_id = $2 ORDER BY n",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert!(
        outcomes
            .iter()
            .any(|o| o.contains("older tool result(s) from the conversation")),
        "{outcomes:?}"
    );
    let all = prompts.lock().unwrap().clone();
    let last = all.last().unwrap();
    assert!(last.contains("cleared to keep this"), "the model is told");
    assert!(
        last.contains("big/service.go"),
        "what was read is still named"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
