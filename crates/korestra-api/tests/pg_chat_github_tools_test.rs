// SPDX-License-Identifier: Apache-2.0
//! GitHub read tools for everything the REST API reads, a pull request's
//! code changes included.
//!
//! Through the chat's tools, with a stand-in for GitHub that answers anything:
//! the tools' own rendering, scope and secret checks are what is tested.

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

fn reads_everything(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "github_read_pull_request", "args": {"repo": "acme/api", "number": 7}},
            {"tool": "github_read_commit", "args": {"repo": "acme/api", "sha": "c1"}},
            {"tool": "github_compare", "args": {"repo": "acme/api", "base": "main", "head": "bulk-desk"}},
            {"tool": "github_list_branches", "args": {"repo": "acme/api"}}
        ])),
        1 => tools(json!([
            {"tool": "github_list_releases", "args": {"repo": "acme/api"}},
            {"tool": "github_list_workflow_runs", "args": {"repo": "acme/api", "branch": "main"}},
            {"tool": "github_read_workflow_run", "args": {"repo": "acme/api", "id": 55}},
            {"tool": "github_read_job_log", "args": {"repo": "acme/api", "job_id": 901}}
        ])),
        2 => tools(json!([
            {"tool": "github_repo_info", "args": {"repo": "acme/api"}},
            {"tool": "github_list_milestones", "args": {"repo": "acme/api"}},
            {"tool": "github_search_issues", "args": {"query": "bulk desk"}},
            {"tool": "github_list_tags", "args": {"repo": "acme/api"}}
        ])),
        3 => tools(json!([
            {"tool": "github_read_release", "args": {"repo": "acme/api", "tag": "v2.0"}},
            {"tool": "github_read_file", "args": {"repo": "acme/api", "path": "auth/token.js", "ref": "bulk-desk"}},
            {"tool": "github_recent_commits", "args": {"repo": "acme/api", "branch": "bulk-desk", "author": "alice"}},
            {"tool": "github_read_pull_request", "args": {"repo": "acme/api", "number": 7, "path": "desk"}}
        ])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    }
}

fn result_of<'a>(
    results: &'a [serde_json::Value],
    tool: &str,
    nth: usize,
) -> &'a serde_json::Value {
    &results
        .iter()
        .filter(|r| r["tool"] == tool)
        .nth(nth)
        .unwrap_or_else(|| panic!("{tool} #{nth} not called: {results:?}"))["result"]
}

#[tokio::test]
async fn chat_reads_a_pull_request_with_its_code_changes_and_the_rest_of_github() {
    let f = fixture().await;
    let (svc, prompts) = model(reads_everything);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("What changed in the bulk desk PR?"),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let system = &messages_of(&sent[0])[0].1;
    for tool in [
        "github_read_pull_request",
        "github_read_commit",
        "github_compare",
        "github_list_branches",
        "github_list_tags",
        "github_list_releases",
        "github_read_release",
        "github_list_workflow_runs",
        "github_read_workflow_run",
        "github_read_job_log",
        "github_repo_info",
        "github_list_milestones",
        "github_search_issues",
    ] {
        assert!(system.contains(tool), "{tool} offered");
    }
    let results = tool_results(sent.last().unwrap());

    // The pull request: head, branches, discussion, checks — and the code.
    let pr = result_of(&results, "github_read_pull_request", 0);
    let text = pr["text"].as_str().unwrap_or_default();
    for needle in [
        "Route bulk enquiries",
        "bulk-desk",
        "main",
        "merged",
        "by lead",
        "orders",
        "build: completed, failure — 2 tests failed",
        "Add desk routing",
        "src/desk.rs (modified, +1 −1)",
        "-national\n+regional",
        "src/new_name.rs (renamed from src/old_name.rs",
        "Why not the national desk?",
        "Review by bob (approved)",
    ] {
        assert!(text.contains(needle), "PR shows {needle:?}: {pr}");
    }
    assert!(
        text.contains("config/.env") && !text.contains("TOKEN=abc"),
        "a secret-bearing path's diff is never shown: {pr}"
    );
    assert!(
        pr["id"].as_str().unwrap().starts_with('L'),
        "an L item: {pr}"
    );
    // Only the files asked for, when a path is given.
    let narrowed = result_of(&results, "github_read_pull_request", 1)["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(narrowed.contains("src/desk.rs") && !narrowed.contains("src/new_name.rs"));

    let commit = result_of(&results, "github_read_commit", 0)["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(commit.contains("Add desk routing") && commit.contains("+regional"));
    assert!(commit.contains("lint: completed, success"), "{commit}");
    let compare = result_of(&results, "github_compare", 0)["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        compare.contains("ahead by 2") && compare.contains("+regional"),
        "{compare}"
    );

    let branches = result_of(&results, "github_list_branches", 0);
    assert_eq!(branches["items"][0]["name"], "main", "{branches}");
    let releases = result_of(&results, "github_list_releases", 0);
    assert!(
        releases.to_string().contains("RELEASE-NOTES-MARKER"),
        "{releases}"
    );
    let runs = result_of(&results, "github_list_workflow_runs", 0);
    assert!(runs.to_string().contains("CI") && runs.to_string().contains("failure"));
    let run = result_of(&results, "github_read_workflow_run", 0);
    assert!(run.to_string().contains("Run tests"), "{run}");
    let log = result_of(&results, "github_read_job_log", 0);
    assert!(log.to_string().contains("JOB-LOG-MARKER"), "{log}");
    assert!(
        !log.to_string()
            .contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
        "a credential line in a log is withheld"
    );
    let info = result_of(&results, "github_repo_info", 0);
    assert!(info.to_string().contains("Order desk API") && info.to_string().contains("Rust"));
    let milestones = result_of(&results, "github_list_milestones", 0);
    assert!(milestones.to_string().contains("March"), "{milestones}");
    let tags = result_of(&results, "github_list_tags", 0);
    assert!(tags.to_string().contains("v2.0"), "{tags}");
    let release = result_of(&results, "github_read_release", 0);
    assert!(
        release.to_string().contains("RELEASE-NOTES-MARKER"),
        "{release}"
    );

    // Searches stay on the repositories in reach.
    let calls = live.called();
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("github_get /search/issues") && c.contains("repo%3Aacme%2Fapi")),
        "{calls:?}"
    );
    // A file and commits at a branch.
    assert!(
        calls.contains(&"github_tree_at acme/api bulk-desk".to_string()),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c.contains("/repos/acme/api/commits?")
            && c.contains("sha=bulk-desk")
            && c.contains("author=alice")),
        "{calls:?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

async fn path_link(f: &Fixture, path: &str) {
    sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind,
                                    page_id, label, created_at)
         VALUES ($1, $2, $3, $4, 'github', 'acme/api', 'repository_path', $5, 'acme/api path', NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(Uuid::new_v4())
    .bind(format!("https://github.com/acme/api/tree/main/{path}"))
    .bind(path)
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

fn reads_beyond_a_path(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "github_read_pull_request", "args": {"repo": "acme/api", "number": 7}},
            {"tool": "github_read_commit", "args": {"repo": "acme/api", "sha": "c1"}},
            {"tool": "github_list_releases", "args": {"repo": "acme/api"}},
            {"tool": "github_read_commit", "args": {"repo": "acme/api", "sha": "c9"}}
        ])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn a_repository_linked_by_a_path_shows_only_that_path() {
    let f = fixture().await;
    path_link(&f, "src").await;
    let (svc, prompts) = model(reads_beyond_a_path);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("What changed?"),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let results = tool_results(sent.last().unwrap());
    let pr = result_of(&results, "github_read_pull_request", 0);
    assert!(
        pr["error"].as_str().unwrap_or("").contains("not in reach"),
        "{pr}"
    );
    let releases = result_of(&results, "github_list_releases", 0);
    assert!(releases["error"]
        .as_str()
        .unwrap_or("")
        .contains("not in reach"));
    // A commit: only its files under the linked path, and how many were left out.
    let commit = result_of(&results, "github_read_commit", 0)["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(commit.contains("src/desk.rs"), "{commit}");
    assert!(!commit.contains("docs/plan.md"), "{commit}");
    assert!(
        commit.contains("1 file outside the linked path"),
        "{commit}"
    );
    // A commit that touches nothing under the path is not read.
    let other = result_of(&results, "github_read_commit", 1);
    assert!(
        other["error"]
            .as_str()
            .unwrap_or("")
            .contains("touches nothing under"),
        "{other}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn keeps_a_pull_request(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "store_items", "args": {"items": [
                {"github_pull_request": 7, "repo": "acme/api"},
                {"github_commit": "c1", "repo": "acme/api"}
            ], "why": "the desk routing change"}}
        ])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "kept"}}])),
    }
}

#[tokio::test]
async fn the_project_agent_keeps_a_pull_request_with_its_diff_in_the_references() {
    let f = fixture().await;
    let (svc, _) = model(keeps_a_pull_request);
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
    assert_eq!(report.references_stored, 2, "{report:?}");
    let indexed: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM reference_entries WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    let all = indexed.join("\n");
    assert!(all.contains("Route bulk enquiries"), "{all}");
    assert!(
        all.contains("+regional"),
        "the diff is in the references: {all}"
    );
    assert!(all.contains("Add desk routing"), "{all}");
    assert!(!all.contains("TOKEN=abc"));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn reads_a_big_change_whole(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "github_read_pull_request", "args": {"repo": "acme/api", "number": 70}},
            {"tool": "github_read_pull_request", "args": {"repo": "acme/api", "number": 70, "whole": true}},
            {"tool": "github_read_commit", "args": {"repo": "acme/api", "sha": "big", "whole": "true"}},
            {"tool": "github_compare", "args": {"repo": "acme/api", "base": "main", "head": "big", "whole": true}}
        ])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    }
}

/// A pull request's code changes were read 8000 characters at a time, in
/// many calls; the tool can read them whole.
#[tokio::test]
async fn a_whole_read_gives_a_big_change_in_one_reply() {
    let f = fixture().await;
    let (svc, prompts) = model(reads_a_big_change_whole);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("Review everything the big PR changes."),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let system = &messages_of(&sent[0])[0].1;
    assert!(
        system.contains("\"whole\""),
        "the tools' guide offers a whole read"
    );
    let results = tool_results(sent.last().unwrap());

    // Without it: one window, and where to continue.
    let windowed = result_of(&results, "github_read_pull_request", 0);
    assert!(windowed["more"]["offset"].is_number(), "{windowed}");
    assert!(!windowed["text"]
        .as_str()
        .unwrap_or_default()
        .contains("LAST-FILE-MARKER"));

    // With it: every file's diff in one reply, nothing left to follow.
    for (tool, nth) in [
        ("github_read_pull_request", 1),
        ("github_read_commit", 0),
        ("github_compare", 0),
    ] {
        let whole = result_of(&results, tool, nth);
        let text = whole["text"].as_str().unwrap_or_default();
        assert!(
            text.chars().count() > 50_000,
            "{tool}: {} characters",
            text.chars().count()
        );
        assert!(
            text.contains("src/big/file_00.rs") && text.contains("LAST-FILE-MARKER"),
            "{tool} shows the first and the last file"
        );
        assert!(whole.get("more").is_none(), "{tool}: nothing more to read");
        assert_eq!(whole["part"]["offset"], 0, "{tool}");
        assert_eq!(
            whole["part"]["shown"], whole["part"]["characters"],
            "{tool}"
        );
    }
    // The same pull request read twice is still one item.
    assert_eq!(
        result_of(&results, "github_read_pull_request", 0)["id"],
        result_of(&results, "github_read_pull_request", 1)["id"]
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn reads_a_big_pull_request_whole(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "github_read_pull_request", "args": {"repo": "acme/api", "number": 70, "whole": true}}
        ])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    }
}

/// A whole read never takes more than a quarter of the model's context
/// window: past that it still says where to continue.
#[tokio::test]
async fn a_whole_read_stops_at_a_quarter_of_the_context_window() {
    let f = fixture().await;
    let (svc, prompts) = model(reads_a_big_pull_request_whole);
    let svc = svc.with_context_window(40_000);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("Review the big PR."),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let results = tool_results(sent.last().unwrap());
    let pr = result_of(&results, "github_read_pull_request", 0);
    let shown = pr["text"].as_str().unwrap_or_default().chars().count();
    // 40 000 tokens / 4 = 10 000 tokens ≈ 30 000 characters.
    assert_eq!(shown, 30_000, "{}", pr["part"]);
    assert_eq!(pr["more"]["offset"], 30_000, "{pr}");
    assert_eq!(pr["more"]["whole"], true, "the next part is read whole too");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
