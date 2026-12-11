// SPDX-License-Identifier: Apache-2.0
//! Set aside holds only project items,
//! through the real project agent loop
//! with a scripted model:
//!
//! - `ignore` records nothing about an item, and removes what an earlier run
//!   set aside about it;
//! - a `set_aside` of personal talk, or one whose reason says the item is not
//!   about the project, is ignored instead — nothing recorded;
//! - a project item set aside (archived) is recorded with its reason and
//!   listed in Review → Set aside; an extraction pass's verdict is not listed.

use serde_json::json;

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

fn sorter(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "CPERS"}},
            {"tool": "slack_read_channel", "args": {"channel": "C1"}},
            {"tool": "confluence_read_page", "args": {"id": "78"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}}
        ])),
        1 => {
            let personal = id_with(prompt, "PERSONAL-MARKER").unwrap_or_default();
            let chat = id_with(prompt, "SLACK-LIVE-MARKER").unwrap_or_default();
            let page = id_with(prompt, "FOLDER-PAGE-MARKER").unwrap_or_default();
            let issue = id_with(prompt, "JIRA-LIVE-MARKER").unwrap_or_default();
            tools(json!([
                {"tool": "ignore", "args": {"ids": [issue]}},
                {"tool": "set_aside", "args": {"id": chat, "reason": "not about the project, token talk"}},
                {"tool": "set_aside", "args": {"id": personal, "reason": "archived"}},
                {"tool": "set_aside", "args": {"id": page, "reason": "archived, replaced by the new runbook"}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "sorted"}}])),
    }
}

#[tokio::test]
async fn only_project_items_are_set_aside_and_the_rest_leaves_no_trace() {
    let f = fixture().await;
    let tenant = *f.ctx.tenant_id.as_uuid();
    let project = *f.project.as_uuid();
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"channels": ["C1", "CPERS"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    // An earlier run set the issue aside as "not about this project"; an
    // extraction pass judged another item so.
    for (source, item, reason, basis) in [
        (
            f.jira_source,
            "jira:PAY-7",
            "not about this project: about token expiry",
            "agent",
        ),
        (
            f.confluence_source,
            "confluence:99",
            "not about this project",
            "h",
        ),
    ] {
        sqlx::query(
            "INSERT INTO item_relevance (tenant_id, project_id, source_id, item_ref, container,
                                         verdict, reason, decided_by, basis_hash, decided_at)
             VALUES ($1, $2, $3, $4, '', 'not_relevant', $5, 'model', $6, NOW())",
        )
        .bind(tenant)
        .bind(project)
        .bind(source)
        .bind(item)
        .bind(reason)
        .bind(basis)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    }

    let live = FakeLive::default();
    let (svc, prompts) = model(sorter);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project,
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
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.set_aside, 1, "only the archived page: {report:?}");
    assert_eq!(report.ignored, 3, "{report:?}");
    let said = prompts.lock().unwrap().join("\n");
    assert!(
        said.contains("ignored: nothing about it is recorded"),
        "the model was told"
    );

    // What the agent recorded: the archived page only, with its reason.
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT item_ref, reason FROM item_relevance
          WHERE tenant_id = $1 AND project_id = $2 AND basis_hash = 'agent'",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(
            "confluence:ENG:78".to_string(),
            "set aside: archived, replaced by the new runbook".to_string()
        )]
    );

    // Nor does the step log keep what was said about an ignored item.
    let details: Vec<String> = sqlx::query_scalar(
        "SELECT detail FROM agent_steps WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert!(
        !details.iter().any(|d| d.contains("token talk")),
        "{details:?}"
    );
    assert!(details
        .iter()
        .any(|d| d.contains("replaced by the new runbook")));

    // Review → Set aside lists it, not the extraction pass's verdict.
    let listed = korestra_api::set_aside::list(&f.pg.pool, tenant, project, None)
        .await
        .unwrap();
    let refs: Vec<&str> = listed
        .iter()
        .map(|i| i["item_ref"].as_str().unwrap())
        .collect();
    assert_eq!(refs, vec!["confluence:ENG:78"], "{listed:?}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn place_sorter(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C1"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}}
        ])),
        1 => {
            let chat = id_with(prompt, "SLACK-LIVE-MARKER").unwrap_or_default();
            let issue = id_with(prompt, "JIRA-LIVE-MARKER").unwrap_or_default();
            tools(json!([
                {"tool": "set_aside", "args": {"id": chat, "whole": true,
                                               "reason": "archived release channel, replaced by #launch"}},
                {"tool": "set_aside", "args": {"id": issue, "whole": true,
                                               "reason": "about another project"}},
                {"tool": "set_aside", "args": {"url": "https://github.com/acme/never-read",
                                               "reason": "an old mirror"}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "sorted places"}}])),
    }
}

/// A whole place (a channel, a repository, a Jira project, a space) that is
/// the project's but can be ignored is set aside and listed; later runs are
/// told to skip it (nothing blocks a read: it is only listed). One not about the project leaves no record, and a place the agent
/// never read from is refused.
#[tokio::test]
async fn a_whole_place_is_set_aside_listed_and_named_to_later_runs() {
    let f = fixture().await;
    let tenant = *f.ctx.tenant_id.as_uuid();
    let project = *f.project.as_uuid();
    let opts = || RunOptions {
        trigger: "manual",
        instruction: None,
        max_steps: MAX_STEPS,
        auto_publish: true,
        shared: false,
        notifier: None,
        compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
        fresh_start: false,
        web: None,
    };
    let live = FakeLive::default();
    let (svc, prompts) = model(place_sorter);
    let report = run_project_agent(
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
    assert_eq!(report.set_aside, 1, "the channel only: {report:?}");
    assert_eq!(report.ignored, 1, "{report:?}");
    let said = prompts.lock().unwrap().join("\n");
    assert!(
        said.contains("did not read anything from"),
        "the unread repository is refused"
    );

    let listed = korestra_api::set_aside::list_places(&f.pg.pool, tenant, project)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["provider"], "slack");
    assert_eq!(listed[0]["container"], "C1");
    assert_eq!(
        listed[0]["reason"],
        "archived release channel, replaced by #launch"
    );
    assert_eq!(listed[0]["decided_by"], "model");

    // The next run is told to skip it.
    let (svc, prompts) = model(|_| tools(json!([{"tool": "finish", "args": {"summary": "x"}}])));
    run_project_agent(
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
    let first = prompts.lock().unwrap()[0].clone();
    assert!(first.contains("SET ASIDE PLACES"), "{first}");
    assert!(first.contains("archived release channel"), "{first}");

    // The owner puts it back: no longer listed, and never set aside again.
    let id: uuid::Uuid = serde_json::from_value(listed[0]["id"].clone()).unwrap();
    assert!(
        korestra_api::set_aside::decide_place(&f.pg.pool, tenant, project, id, true)
            .await
            .unwrap()
    );
    assert!(
        korestra_api::set_aside::list_places(&f.pg.pool, tenant, project)
            .await
            .unwrap()
            .is_empty()
    );
    let (svc, prompts) = model(place_sorter);
    let report = run_project_agent(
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
    assert_eq!(report.set_aside, 0, "{report:?}");
    assert!(prompts
        .lock()
        .unwrap()
        .join("\n")
        .contains("put back by the owner"));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
