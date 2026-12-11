// SPDX-License-Identifier: Apache-2.0
//! Issues and pull requests with their discussion, for chat and the project
//! agent.
//! An agent reported that the GitHub tools read files and commits but not the
//! discussion of pull requests, where decisions are often made.

use serde_json::json;
use uuid::Uuid;

use korestra_api::chat::{chat_turn, ChatInput};
use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn input(message: &str) -> ChatInput {
    ChatInput {
        message: message.into(),
        history: vec![],
        include_sources: true,
        include_pending: false,
    }
}

fn reader(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "github_list_issues", "args": {"repo": "acme/api", "pulls": true, "since": "2026-09-01"}},
            {"tool": "github_read_issue", "args": {"repo": "acme/api", "number": 12}}
        ])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn chat_lists_pull_requests_and_reads_one_with_its_reviews() {
    let f = fixture().await;
    let (svc, prompts) = model(reader);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("Why did we choose backoff?"),
    )
    .await
    .unwrap();

    let calls = live.called();
    assert!(
        calls.contains(&"github_issues acme/api all page=1 since=2026-09-01".to_string()),
        "{calls:?}"
    );
    assert!(
        calls.contains(&"github_issue acme/api 12".to_string()),
        "{calls:?}"
    );
    let sent = prompts.lock().unwrap().clone();
    let system = &messages_of(&sent[0])[0].1;
    for tool in ["github_list_issues", "github_read_issue", "review comments"] {
        assert!(system.contains(tool), "the guide names {tool}");
    }
    let results = tool_results(&sent[1]);
    let listed = results[0]["result"]["items"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "only pull requests: {listed:?}");
    assert_eq!(listed[0]["number"], 12);
    assert!(
        results[1]["result"]
            .to_string()
            .contains("PR-REVIEW-MARKER"),
        "{:?}",
        results[1]
    );
    assert!(results[1]["result"]["id"]
        .as_str()
        .unwrap()
        .starts_with('L'));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// A repository linked only by a path has no issues in reach.
#[tokio::test]
async fn a_repository_linked_only_by_a_path_has_no_issues_in_reach() {
    let f = fixture().await;
    sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind,
                                    page_id, label, created_at)
         VALUES ($1, $2, $3, 'https://github.com/acme/api/tree/main/auth', 'github', 'acme/api',
                 'repository_path', 'auth', 'acme/api auth', NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(Uuid::new_v4())
    .execute(&f.pg.pool)
    .await
    .unwrap();
    let (svc, prompts) = model(reader);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("Why did we choose backoff?"),
    )
    .await
    .unwrap();
    assert!(
        !live.called().iter().any(|c| c.starts_with("github_issue")),
        "{:?}",
        live.called()
    );
    let results = tool_results(&prompts.lock().unwrap()[1]);
    assert!(
        results[1]["result"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("only the linked path"),
        "{results:?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn keeper(prompt: &str) -> String {
    if prompt.contains("\"stored_items\"") {
        tools(json!([{"tool": "finish", "args": {"summary": "kept the pull request"}}]))
    } else {
        tools(json!([{"tool": "store_items", "args": {"items": [
            {"github_issue": 12, "repo": "acme/api"}
        ]}}]))
    }
}

#[tokio::test]
async fn the_project_agent_keeps_a_pull_request_whole_with_its_discussion() {
    let f = fixture().await;
    let live = FakeLive::default();
    let (svc, _) = model(keeper);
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
        RunOptions {
            trigger: "manual",
            instruction: None,
            max_steps: 4,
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
    assert_eq!(report.references_stored, 1, "{report:?}");
    let kept: String = sqlx::query_scalar(
        "SELECT string_agg(body, ' ') FROM reference_entries WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    for said in [
        "GitHub pull request #12 in acme/api",
        "Comment by bo on 2026-09-19 09:00 UTC: Why not both?",
        "(changes requested): PR-REVIEW-MARKER",
    ] {
        assert!(kept.contains(said), "{said} in {kept}");
    }

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
