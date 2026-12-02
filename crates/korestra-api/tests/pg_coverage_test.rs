// SPDX-License-Identifier: Apache-2.0
//! Coverage, through the real project agent
//! loop with a scripted model and a stand-in for the providers:
//!
//! - every link and watched place is listed with its last successful read,
//!   its last error, or "never read" — kept across runs, not only named once
//!   inside a run;
//! - the memory update's cost is shown from the existing usage figures.

use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const MAX_STEPS: usize = 6;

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

fn reader(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}},
            {"tool": "slack_read_channel", "args": {"channel": "C9"}}
        ])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "read what I could"}}])),
    }
}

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
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $4, NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(Uuid::new_v4())
    .bind(url)
    .bind(provider)
    .bind(container)
    .bind(kind)
    .bind(page)
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

fn by_url<'a>(list: &'a Value, url: &str) -> &'a Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|l| l["url"] == url)
        .unwrap_or_else(|| panic!("{url} in {list}"))
}

#[tokio::test]
async fn links_and_watched_places_show_their_last_read_error_or_never_read() {
    let f = fixture().await;
    link(
        &f,
        "https://acme.atlassian.net/browse/PAY-7",
        "jira",
        "PAY",
        "jira_issue",
        Some("PAY-7"),
    )
    .await;
    link(
        &f,
        "https://acme.slack.com/archives/C9",
        "slack",
        "C9",
        "slack_channel",
        None,
    )
    .await;
    link(
        &f,
        "https://github.com/acme/api",
        "github",
        "acme/api",
        "repository",
        None,
    )
    .await;
    sqlx::query(
        "INSERT INTO agent_sources (tenant_id, project_id, id, provider, kind, container, item,
                                    url, label, why, added_at, updated_at)
         VALUES ($1, $2, $3, 'web', 'web_page', 'example.org', 'https://example.org/spec',
                 'https://example.org/spec', 'The spec page', 'the spec', NOW(), NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(Uuid::new_v4())
    .execute(&f.pg.pool)
    .await
    .unwrap();

    let live = FakeLive {
        unavailable: vec!["slack"],
        ..FakeLive::default()
    };
    let (svc, _) = model(reader);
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
            trigger: "manual",
            instruction: None,
            max_steps: MAX_STEPS,
            auto_publish: true,
            shared: false,
            notifier: None,
            compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
            fresh_start: false,
            web: None,
        },
    )
    .await
    .unwrap();

    let (status, cov) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/coverage", f.project),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{cov}");
    let jira = by_url(&cov["links"], "https://acme.atlassian.net/browse/PAY-7");
    assert_eq!(jira["state"], "ok", "{jira}");
    assert!(jira["last_ok_at"].is_string(), "{jira}");
    let slack = by_url(&cov["links"], "https://acme.slack.com/archives/C9");
    assert_eq!(slack["state"], "failing", "{slack}");
    assert!(!slack["last_error"].as_str().unwrap().is_empty(), "{slack}");
    assert!(slack["last_ok_at"].is_null());
    let github = by_url(&cov["links"], "https://github.com/acme/api");
    assert_eq!(github["state"], "never_read", "{github}");
    let watched = by_url(&cov["watched"], "https://example.org/spec");
    assert_eq!(watched["state"], "never_read", "{watched}");
    // The memory update's cost, from the usage figures (none yet).
    assert!(cov["memory_updates"]["count"].is_number(), "{cov}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn searcher(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([
            {"tool": "confluence_search", "args": {"query": "deploy"}},
            {"tool": "jira_search", "args": {"query": "deploy"}},
            {"tool": "slack_search", "args": {"query": "deploy"}}
        ])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "searched"}}])),
    }
}

fn options() -> RunOptions {
    RunOptions {
        trigger: "manual",
        instruction: None,
        max_steps: MAX_STEPS,
        auto_publish: true,
        shared: false,
        notifier: None,
        compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
        fresh_start: false,
        web: None,
    }
}

/// A failed search names no place:
/// when the run may read only the links and one link of that kind exists,
/// the search could only have been inside it, so the error is that link's;
/// otherwise it is listed as not tied to a place, and a later search of the
/// same kind that works clears it. A search the run was not offered read
/// nothing and is not recorded.
#[tokio::test]
async fn a_failed_search_is_its_only_links_error_or_listed_as_not_tied_to_a_place() {
    let f = fixture().await;
    link(
        &f,
        "https://acme.slack.com/archives/C9",
        "slack",
        "C9",
        "slack_channel",
        None,
    )
    .await;
    link(
        &f,
        "https://acme.atlassian.net/wiki/spaces/ENG",
        "confluence",
        "ENG",
        "confluence_space",
        None,
    )
    .await;
    link(
        &f,
        "https://acme.atlassian.net/browse/PAY-7",
        "jira",
        "PAY",
        "jira_issue",
        Some("PAY-7"),
    )
    .await;
    link(
        &f,
        "https://acme.atlassian.net/jira/software/projects/OPS",
        "jira",
        "OPS",
        "jira_project",
        None,
    )
    .await;
    let coverage = format!("/api/v1/projects/{}/coverage", f.project);

    let live = FakeLive {
        failing_searches: vec!["confluence", "jira"],
        ..FakeLive::default()
    };
    let (svc, _) = model(searcher);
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
        options(),
    )
    .await
    .unwrap();
    let (status, cov) = call(&f.state, "GET", &coverage, None).await;
    assert_eq!(status.as_u16(), 200, "{cov}");
    // One Confluence link: the search was inside it.
    let wiki = by_url(&cov["links"], "https://acme.atlassian.net/wiki/spaces/ENG");
    assert_eq!(wiki["state"], "failing", "{wiki}");
    let error = wiki["last_error"].as_str().unwrap();
    assert!(
        error.contains("confluence_search") && error.contains("503"),
        "{wiki}"
    );
    // Slack's search needs a person's token, so it was not offered: it read
    // nothing, and nothing is said about the Slack link.
    let slack = by_url(&cov["links"], "https://acme.slack.com/archives/C9");
    assert_eq!(slack["state"], "never_read", "{slack}");
    // Two Jira links: the search is neither's.
    for url in [
        "https://acme.atlassian.net/browse/PAY-7",
        "https://acme.atlassian.net/jira/software/projects/OPS",
    ] {
        let jira = by_url(&cov["links"], url);
        assert_eq!(jira["state"], "never_read", "{jira}");
    }
    let unplaced = cov["unplaced"]
        .as_array()
        .unwrap_or_else(|| panic!("{cov}"));
    assert_eq!(unplaced.len(), 1, "{cov}");
    assert_eq!(unplaced[0]["provider"], "jira", "{cov}");
    assert_eq!(unplaced[0]["state"], "failing", "{cov}");
    assert!(
        unplaced[0]["last_error"]
            .as_str()
            .unwrap()
            .contains("jira_search"),
        "{cov}"
    );

    // Jira answers again: the next run's search clears it.
    let live = FakeLive {
        failing_searches: vec!["confluence"],
        ..FakeLive::default()
    };
    let (svc, _) = model(searcher);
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
        options(),
    )
    .await
    .unwrap();
    let (_, cov) = call(&f.state, "GET", &coverage, None).await;
    let unplaced = cov["unplaced"].as_array().unwrap();
    assert_eq!(unplaced.len(), 1, "{cov}");
    assert_eq!(unplaced[0]["state"], "ok", "{cov}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn issue_reader(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([{"tool": "jira_read_issue", "args": {"key": "PAY-7"}}])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "read the issue"}}])),
    }
}

/// Shared-mode e2e: the project linked a Jira search
/// (`?jql=labels=…`) and the agent kept four of its issues, yet Coverage said
/// the link was "never read" — an issue key names no place a search link
/// can be matched with. In a run that may read only the links, a Jira item
/// read can only have come through the project's one Jira search link.
#[tokio::test]
async fn a_jira_search_link_is_read_when_its_issues_are() {
    let f = fixture().await;
    let url = "https://acme.atlassian.net/issues/?jql=labels%3Dkorestra";
    link(&f, url, "jira", "", "jira_filter", Some("labels=korestra")).await;
    let live = FakeLive::default();
    let (svc, _) = model(issue_reader);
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
        options(),
    )
    .await
    .unwrap();
    let (status, cov) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/coverage", f.project),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{cov}");
    let search = by_url(&cov["links"], url);
    assert_eq!(search["state"], "ok", "{search}");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn jira_searcher(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([{"tool": "jira_search", "args": {"query": "pilot"}}])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "searched Jira"}}])),
    }
}

/// The same pass, live again: the next run only searched Jira. A search that
/// worked in a links-only run with one Jira link could only have been inside
/// it — as a failed one already counts as that link's error.
#[tokio::test]
async fn a_search_that_worked_inside_the_only_link_reads_it() {
    let f = fixture().await;
    let url = "https://acme.atlassian.net/issues/?jql=labels%3Dkorestra";
    link(&f, url, "jira", "", "jira_filter", Some("labels=korestra")).await;
    let live = FakeLive::default();
    let (svc, _) = model(jira_searcher);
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
        options(),
    )
    .await
    .unwrap();
    let (_, cov) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/coverage", f.project),
        None,
    )
    .await;
    assert_eq!(by_url(&cov["links"], url)["state"], "ok", "{cov}");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
