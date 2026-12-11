// SPDX-License-Identifier: Apache-2.0
//! The project agent:
//! - two kinds of instructions: one for the next run only, one for every run;
//! - a button above the conflicts checks them again;
//! - the model can ask to keep a whole document a tool read (API or MCP);
//! - the last run updates memory from the latest memory;
//! - it reads the linked Slack channels, as it reads Confluence and GitHub;
//! - the Jira tool takes every kind of Jira filter.
//!
//! A scripted model drives the real loop, tools and ledger; a stand-in answers
//! for the providers.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::project_agent::{run_project_agent, AgentRunReport, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

async fn link(
    f: &Fixture,
    url: &str,
    provider: &str,
    container: &str,
    kind: &str,
    page: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind,
                                    page_id, label, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(Uuid::new_v4())
    .bind(url)
    .bind(provider)
    .bind(container)
    .bind(kind)
    .bind(page)
    .bind(format!("{provider} {kind} {container}"))
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

async fn folder_link(f: &Fixture) {
    link(
        f,
        "https://acme.atlassian.net/wiki/spaces/ENG/folder/77",
        "confluence",
        "ENG",
        "confluence_folder",
        Some("77"),
    )
    .await;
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

async fn run_with(
    f: &Fixture,
    live: &FakeLive,
    svc: &korestra_model::ModelService,
    opts: RunOptions,
) -> AgentRunReport {
    run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: svc,
            model_name: "fake",
            live: Some(live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        opts,
    )
    .await
    .unwrap()
}

fn finish(_: &str) -> String {
    tools(json!([{"tool": "finish", "args": {"summary": "done"}}]))
}

async fn instructions(f: &Fixture) -> Value {
    let (status, body) = call(
        &f.state,
        "GET",
        &format!(
            "/api/v1/projects/{}/agent/instructions",
            f.project.as_uuid()
        ),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    body
}

// ---------------------------------------------------------------------------
// 1. Owner instructions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_run_and_next_run_instructions_reach_the_agent_and_the_next_one_is_used_once() {
    let f = fixture().await;
    let live = FakeLive::default();
    let project = *f.project.as_uuid();
    let (status, body) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{project}/agent/instructions"),
        Some(json!({"always": "ALWAYS-MARKER: look at refunds first.",
                    "next": "NEXT-MARKER: read folder 77 again."})),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let got = instructions(&f).await;
    assert_eq!(got["always"], "ALWAYS-MARKER: look at refunds first.");
    assert_eq!(got["next"], "NEXT-MARKER: read folder 77 again.");

    // Too long: refused, nothing changed.
    let (status, body) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{project}/agent/instructions"),
        Some(json!({"always": "x".repeat(4_001), "next": ""})),
    )
    .await;
    assert_eq!(status.as_u16(), 422, "{body}");
    assert_eq!(instructions(&f).await["always"], got["always"]);

    // A run that fails keeps the next-run instruction for the next run.
    let (broken, _) = model(|_| "not json at all {".into());
    let failed = run_with(&f, &live, &broken, options(6)).await;
    assert_eq!(failed.status, "failed", "{failed:?}");
    assert_eq!(instructions(&f).await["next"], got["next"]);

    // A run that ends uses both, then the next-run one is cleared.
    let (svc, prompts) = model(finish);
    let first = run_with(&f, &live, &svc, options(3)).await;
    assert_eq!(first.status, "done", "{first:?}");
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(
        prompt.contains("ALWAYS-MARKER") && prompt.contains("NEXT-MARKER"),
        "{prompt}"
    );
    let after = instructions(&f).await;
    assert_eq!(after["always"], got["always"]);
    assert_eq!(after["next"], "", "used once");
    let recorded: String = sqlx::query_scalar(
        "SELECT instructions FROM agent_runs WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(project)
    .bind(first.id)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(recorded.contains("NEXT-MARKER"), "{recorded}");

    let (svc, prompts) = model(finish);
    run_with(&f, &live, &svc, options(3)).await;
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("ALWAYS-MARKER"), "every run");
    assert!(!prompt.contains("NEXT-MARKER"), "not again");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// 2. Check conflicts again
// ---------------------------------------------------------------------------

#[tokio::test]
async fn check_conflicts_again_is_a_run_told_to_look_for_the_answers() {
    let f = fixture().await;
    let live = FakeLive::default();
    // Without a model the button says why, and starts nothing.
    let (status, body) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/conflicts/verify", f.project.as_uuid()),
        Some(json!({})),
    )
    .await;
    assert_eq!(status.as_u16(), 503, "{body}");
    assert_eq!(body["error"], "model_not_configured", "{body}");

    let (svc, prompts) = model(finish);
    let report = run_with(&f, &live, &svc, RunOptions::verify_conflicts()).await;
    assert_eq!(report.status, "done", "{report:?}");
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("Check every open conflict"), "{prompt}");
    // The answer is looked for everywhere, not only in newer data, and
    // without reading everything.
    for words in [
        "not only in newer data",
        "search_memory",
        "live tools of every connected source",
        "authoritative source",
        "do not read everything",
    ] {
        assert!(prompt.contains(words), "{words}: {prompt}");
    }
    let trigger: String = sqlx::query_scalar("SELECT trigger FROM agent_runs WHERE id = $1")
        .bind(report.id)
        .fetch_one(&f.pg.pool)
        .await
        .unwrap();
    assert_eq!(trigger, "verify");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// 3. Whole items, stored without the model repeating them
// ---------------------------------------------------------------------------

fn storer(prompt: &str) -> String {
    if prompt.contains("\"stored_items\"") {
        return finish(prompt);
    }
    tools(json!([{"tool": "store_items", "args": {"items": [
        {"confluence_page": "78"},
        {"jira_issue": "PAY-7"},
        {"confluence_page": "123"}
    ]}}]))
}

#[tokio::test]
async fn store_items_stores_whole_items_the_model_never_read() {
    let f = fixture().await;
    folder_link(&f).await;
    let live = FakeLive::default();
    let (svc, prompts) = model(storer);
    let report = run_with(&f, &live, &svc, options(4)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let told = prompts.lock().unwrap().join("\n");
    // The model got titles back, never the text.
    assert!(told.contains("Refund runbook"), "{told}");
    assert!(
        !told.contains("FOLDER-PAGE-MARKER"),
        "the page text was shown"
    );
    assert!(
        !told.contains("JIRA-LIVE-MARKER"),
        "the issue text was shown"
    );
    // Page 123 is outside the linked folder: refused like a read.
    assert!(told.contains("outside the linked page/folder"), "{told}");
    assert_eq!(report.references_stored, 2, "{report:?}");
    // Stored whole, and searchable.
    let bodies: Vec<String> = sqlx::query_scalar(
        "SELECT e.body FROM reference_entries e WHERE e.tenant_id = $1 AND e.project_id = $2
            AND e.entry_kind = 'content'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    let all = bodies.join("\n");
    assert!(
        all.contains("refunds are reconciled nightly from the bank file"),
        "{all}"
    );
    assert!(all.contains("tokens expire after one hour"), "{all}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn many(prompt: &str) -> String {
    if prompt.contains("\"stored\":[") || prompt.contains("\"stored\": [") {
        return finish(prompt);
    }
    match (
        id_with(prompt, "FOLDER-PAGE-MARKER"),
        id_with(prompt, "JIRA-LIVE-MARKER"),
    ) {
        (Some(page), Some(issue)) => tools(json!([
            {"tool": "store_reference", "args": {"ids": [page, issue], "why": "both matter"}}
        ])),
        _ => tools(json!([
            {"tool": "confluence_read_page", "args": {"id": "78"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}}
        ])),
    }
}

#[tokio::test]
async fn store_reference_takes_many_ids_at_once() {
    let f = fixture().await;
    folder_link(&f).await;
    let live = FakeLive::default();
    let (svc, _) = model(many);
    let report = run_with(&f, &live, &svc, options(5)).await;
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.references_stored, 2, "{report:?}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// 4. Writes compare with the latest memory
// ---------------------------------------------------------------------------

/// Reads the draft; while it does, someone publishes "nightly"; then it
/// proposes "hourly" from the draft.
struct Racing {
    state: korestra_api::AppState,
    project: Uuid,
    prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl korestra_model::Provider for Racing {
    fn model_id(&self) -> String {
        "racing".into()
    }
    async fn complete(
        &self,
        prompt: String,
    ) -> Result<korestra_model::ProviderResponse, korestra_model::ProviderFailure> {
        self.prompts.lock().unwrap().push(prompt.clone());
        let text = if prompt.contains("conflict-classification-v1") {
            json!({"schema_version": "conflict-classification-v1", "comparisons": []}).to_string()
        // What the tools answered, not the tool guide (which names a CI
        // status "queued").
        } else if serde_json::to_string(&tool_results(&prompt))
            .unwrap_or_default()
            .contains("queued")
        {
            finish(&prompt)
        } else if let Some(draft) = id_with(&prompt, "OLD-HOURLY-MARKER") {
            // Published by someone else after this run started.
            let (status, created) = call(
                &self.state,
                "POST",
                &format!("/api/v1/projects/{}/proposals", self.project),
                Some(json!({
                    "project_id": self.project, "title": "nightly", "relationship": "new",
                    "candidate": {"subject": "Refunds", "predicate": "reconciliation schedule",
                                  "object_value": "nightly",
                                  "statement": "Refunds are reconciled nightly.",
                                  "kind": "decision", "modality": "asserted", "evidence": []},
                    "neighbor": {"subject": "", "predicate": "", "object_value": null,
                                 "statement": "", "kind": "", "modality": "", "evidence": []},
                    "missing_information": []
                })),
            )
            .await;
            assert_eq!(status.as_u16(), 201, "{created}");
            let id = created["id"].as_str().unwrap().to_string();
            let (status, body) = call(
                &self.state,
                "POST",
                &format!("/api/v1/projects/{}/proposals/{id}/resolve", self.project),
                Some(json!({"proposal_version": 1, "decision": "approve_new"})),
            )
            .await;
            assert_eq!(status.as_u16(), 200, "{body}");
            tools(json!([{"tool": "propose_memory", "args": {
                "statement": "Refunds are reconciled hourly.",
                "subject": "Refunds", "predicate": "reconciliation schedule", "value": "hourly",
                "evidence": [{"id": draft, "quote": "refunds are reconciled hourly by the finance job"}]}}]))
        } else {
            tools(json!([{"tool": "confluence_read_page", "args": {"id": "80"}}]))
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
async fn a_proposal_is_compared_with_memory_published_after_the_run_started() {
    let f = fixture().await;
    folder_link(&f).await;
    let live = FakeLive::default();
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let svc = korestra_model::ModelService::new(
        Box::new(Racing {
            state: f.state.clone(),
            project: *f.project.as_uuid(),
            prompts: prompts.clone(),
        }),
        u64::MAX,
    );
    let report = run_with(&f, &live, &svc, options(5)).await;
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(
        report.conflicts, 1,
        "hourly disagrees with what was just published: {report:?}"
    );
    assert_eq!(report.published, 0, "{report:?}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// 6. A linked source that cannot be read is said, not skipped
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_linked_source_without_credentials_is_named_to_the_agent_and_in_the_run() {
    let f = fixture().await;
    link(
        &f,
        "https://acme.slack.com/archives/C1",
        "slack",
        "C1",
        "slack_channel",
        None,
    )
    .await;
    let live = FakeLive {
        // Neither a bot token nor a person's token.
        unavailable: vec!["slack", "slack-user"],
        ..Default::default()
    };
    let (svc, prompts) = model(finish);
    let report = run_with(&f, &live, &svc, options(3)).await;
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(
        prompt.to_lowercase().contains("cannot be read")
            && prompt.contains("Slack is not connected"),
        "{prompt}"
    );
    assert_eq!(report.unreadable.len(), 1, "{report:?}");
    assert!(report.unreadable[0].contains("C1"), "{report:?}");
    assert!(report.summary.contains("not read"), "{report:?}");
    let notices: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_steps WHERE run_id = $1 AND kind = 'notice'
            AND outcome ILIKE '%slack%'",
    )
    .bind(report.id)
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(notices, 1);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn hurried(prompt: &str) -> String {
    let _ = prompt;
    finish(prompt)
}

#[tokio::test]
async fn before_it_finishes_the_agent_is_reminded_once_of_links_it_did_not_look_at() {
    let f = fixture().await;
    folder_link(&f).await;
    link(
        &f,
        "https://acme.slack.com/archives/C1",
        "slack",
        "C1",
        "slack_channel",
        None,
    )
    .await;
    let live = FakeLive::default();
    let (svc, prompts) = model(hurried);
    let report = run_with(&f, &live, &svc, options(5)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let all = prompts.lock().unwrap().clone();
    assert_eq!(all.len(), 2, "reminded once, then allowed to finish");
    assert!(
        all[1].contains("not looked at") && all[1].contains("C1") && all[1].contains("77"),
        "{}",
        all[1]
    );

    // An agent that looked at every link is not reminded.
    fn thorough(prompt: &str) -> String {
        if prompt.contains("\"messages\"") && prompt.contains("\"pages\"") {
            return finish(prompt);
        }
        tools(json!([
            {"tool": "confluence_search", "args": {"query": ""}},
            {"tool": "slack_read_channel", "args": {"channel": "C1"}}
        ]))
    }
    let (svc, prompts) = model(thorough);
    run_with(&f, &live, &svc, options(5)).await;
    assert!(!prompts.lock().unwrap().join("\n").contains("not looked at"));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// 7. Jira: any filter
// ---------------------------------------------------------------------------

fn jql(prompt: &str) -> String {
    if prompt.contains("\"issues\"") {
        return finish(prompt);
    }
    tools(json!([{"tool": "jira_search", "args": {
        "jql": "component = \"Refunds\" AND status != Done ORDER BY priority DESC"}}]))
}

#[tokio::test]
async fn jira_search_takes_any_jql_inside_the_links() {
    let f = fixture().await;
    link(
        &f,
        "https://acme.atlassian.net/browse/PAY",
        "jira",
        "PAY",
        "jira_project",
        None,
    )
    .await;
    let live = FakeLive::default();
    let (svc, _) = model(jql);
    run_with(&f, &live, &svc, options(4)).await;
    let calls = live.called();
    let sent = calls
        .iter()
        .find(|c| c.starts_with("jira_jql_search"))
        .unwrap_or_else(|| panic!("{calls:?}"));
    assert!(
        sent.contains("(project in (\"PAY\")) AND (component = \"Refunds\" AND status != Done)"),
        "{sent}"
    );
    assert!(sent.ends_with("ORDER BY priority DESC"), "{sent}");
    // A JQL alone is not also a text search (seen live: every JQL search
    // came back empty because it was also sent as `text ~ "<the JQL>"`).
    assert!(!sent.contains("text ~"), "{sent}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn filtered(prompt: &str) -> String {
    if prompt.contains("\"issues\"") || prompt.contains("outside") {
        return finish(prompt);
    }
    tools(json!([
        {"tool": "jira_search", "args": {"query": "refunds"}},
        {"tool": "jira_read_issue", "args": {"key": "PAY-99"}}
    ]))
}

#[tokio::test]
async fn a_jira_filter_link_is_the_scope_of_every_jira_read() {
    let f = fixture().await;
    link(
        &f,
        "https://acme.atlassian.net/issues/?filter=10001",
        "jira",
        "",
        "jira_filter",
        Some("filter = 10001"),
    )
    .await;
    let live = FakeLive::default();
    let (svc, prompts) = model(filtered);
    run_with(&f, &live, &svc, options(4)).await;
    let calls = live.called();
    let sent = calls
        .iter()
        .find(|c| c.starts_with("jira_jql_search"))
        .unwrap_or_else(|| panic!("{calls:?}"));
    assert!(sent.contains("(filter = 10001)"), "{sent}");
    assert!(sent.contains("text ~ \"refunds\""), "{sent}");
    // An issue the filter does not match is refused.
    assert!(
        prompts
            .lock()
            .unwrap()
            .join("\n")
            .contains("PAY-99 is outside"),
        "{calls:?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Reads the page, then asks for it whole with store_items (seen live: an
/// item already read came back as `"stored": []`).
fn read_then_store(prompt: &str) -> String {
    if prompt.contains("\"stored_items\"") {
        return finish(prompt);
    }
    if prompt.contains("FOLDER-PAGE-MARKER") {
        return tools(
            json!([{"tool": "store_items", "args": {"items": [{"confluence_page": "78"}]}}]),
        );
    }
    tools(json!([{"tool": "confluence_read_page", "args": {"id": "78"}}]))
}

#[tokio::test]
async fn store_items_keeps_an_item_already_read_too() {
    let f = fixture().await;
    folder_link(&f).await;
    let live = FakeLive::default();
    let (svc, prompts) = model(read_then_store);
    let report = run_with(&f, &live, &svc, options(5)).await;
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.references_stored, 1, "{report:?}");
    let told = prompts.lock().unwrap().join("\n");
    assert!(told.contains("\"stored\":[{\"characters\""), "{told}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
