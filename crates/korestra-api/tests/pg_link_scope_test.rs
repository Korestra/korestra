// SPDX-License-Identifier: Apache-2.0
//! A link's scope is what it points at: a link to a Confluence folder is
//! searched there first, not across the whole space, and the same holds for
//! every kind of source.
//!
//! Exercised through the read tools the agents share, with a stand-in for the
//! providers that answers anything: the tools' own checks are what is tested.

use serde_json::json;
use uuid::Uuid;

use korestra_api::chat::{chat_turn, ChatInput};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

async fn link(f: &Fixture, provider: &str, kind: &str, container: &str, page: Option<&str>) {
    sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind,
                                    page_id, label, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(Uuid::new_v4())
    .bind(format!(
        "https://example/{kind}/{container}/{}",
        page.unwrap_or("")
    ))
    .bind(provider)
    .bind(container)
    .bind(kind)
    .bind(page)
    .bind(format!("{kind} {container}"))
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

fn input(message: &str) -> ChatInput {
    ChatInput {
        message: message.into(),
        history: vec![],
        include_sources: true,
        include_pending: false,
    }
}

fn scoped_reader(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "confluence_search", "args": {"query": "refunds"}},
            {"tool": "confluence_read_page", "args": {"id": "123"}},
            {"tool": "confluence_read_page", "args": {"id": "78"}},
            {"tool": "github_list_files", "args": {"repo": "acme/api"}}
        ]));
    }
    if steps_so_far(prompt) == 1 {
        return tools(json!([
            {"tool": "github_read_file", "args": {"repo": "acme/api", "path": "README.md"}},
            {"tool": "jira_search", "args": {"query": "tokens"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-8"}},
            {"tool": "slack_read_channel", "args": {"channel": "C1"}}
        ]));
    }
    if steps_so_far(prompt) == 2 {
        return tools(json!([
            {"tool": "slack_read_thread", "args": {"channel": "C1", "ts": "1712345678.123456"}},
            {"tool": "slack_read_thread", "args": {"channel": "C1", "ts": "9.9"}}
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

#[tokio::test]
async fn each_read_tool_stays_inside_what_the_link_points_at() {
    let f = fixture().await;
    // The fixture's sources name ENG, acme/api, PAY and C1 as whole
    // containers. The person linked a folder, a path, an issue and a message.
    link(&f, "confluence", "confluence_folder", "ENG", Some("77")).await;
    link(&f, "github", "repository_path", "acme/api", Some("auth")).await;
    link(&f, "jira", "jira_issue", "PAY", Some("PAY-7")).await;
    link(
        &f,
        "slack",
        "slack_message",
        "C1",
        Some("p1712345678123456"),
    )
    .await;

    let (svc, prompts) = model(scoped_reader);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("What do we know about refunds?"),
    )
    .await
    .unwrap();

    let called = live.called();
    assert!(
        called.iter().any(|c| c.starts_with("confluence_find")
            && c.contains("roots=77")
            && c.contains("spaces= ")),
        "the search is limited to the folder, not the space: {called:?}"
    );
    assert!(
        !called
            .iter()
            .any(|c| c.starts_with("confluence_search ENG")),
        "the whole space is never searched: {called:?}"
    );
    let results: Vec<serde_json::Value> = prompts
        .lock()
        .unwrap()
        .iter()
        .flat_map(|p| tool_results(p))
        .collect();
    let result_of = |tool: &str, key: &str, value: &str| {
        results
            .iter()
            .find(|r| r["tool"] == tool && r["args"][key] == value)
            .cloned()
            .unwrap_or_else(|| panic!("no {tool} {value} in {results:#?}"))
    };
    let outside = result_of("confluence_read_page", "id", "123");
    assert!(
        outside["result"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("outside"),
        "{outside}"
    );
    let inside = result_of("confluence_read_page", "id", "78");
    assert!(
        inside.to_string().contains("FOLDER-PAGE-MARKER"),
        "{inside}"
    );

    let files = results
        .iter()
        .find(|r| r["tool"] == "github_list_files")
        .unwrap();
    assert_eq!(
        files["result"]["files"],
        json!(["auth/token.js"]),
        "{files}"
    );
    let readme = result_of("github_read_file", "path", "README.md");
    assert!(
        readme["result"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("outside"),
        "{readme}"
    );

    assert!(
        called
            .iter()
            .any(|c| c.starts_with("jira_find") && c.contains("issues=PAY-7")),
        "{called:?}"
    );
    let other_issue = result_of("jira_read_issue", "key", "PAY-8");
    assert!(
        other_issue["result"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("outside"),
        "{other_issue}"
    );
    assert!(
        !called.iter().any(|c| c.starts_with("jira_issue PAY-8")),
        "{called:?}"
    );

    let channel = result_of("slack_read_channel", "channel", "C1");
    assert!(
        channel["result"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("thread"),
        "a message link is its thread, not the channel: {channel}"
    );
    assert!(
        !called.iter().any(|c| c.starts_with("slack_history C1")),
        "{called:?}"
    );
    let thread = result_of("slack_read_thread", "ts", "1712345678.123456");
    assert!(thread.to_string().contains("THREAD-MARKER"), "{thread}");
    let other_thread = result_of("slack_read_thread", "ts", "9.9");
    assert!(
        other_thread["result"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("outside"),
        "{other_thread}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn lister(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "confluence_search", "args": {"query": ""}},
            {"tool": "confluence_read_page", "args": {"id": "77"}}
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

/// Seen live: the agent read the linked folder's id as a page (404) and
/// concluded the link was broken. An empty search lists what is under the
/// linked folder, and reading the folder itself says how to see inside it.
#[tokio::test]
async fn a_linked_folder_is_listed_not_read_as_a_page() {
    let f = fixture().await;
    link(&f, "confluence", "confluence_folder", "ENG", Some("77")).await;
    let (svc, prompts) = model(lister);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("What is in the folder?"),
    )
    .await
    .unwrap();
    let results: Vec<serde_json::Value> = prompts
        .lock()
        .unwrap()
        .iter()
        .flat_map(|p| tool_results(p))
        .collect();
    let listing = results
        .iter()
        .find(|r| r["tool"] == "confluence_search")
        .unwrap();
    assert!(
        listing.to_string().contains("Refund runbook"),
        "an empty search lists the pages under the folder: {listing}"
    );
    let folder = results
        .iter()
        .find(|r| r["tool"] == "confluence_read_page")
        .unwrap();
    assert!(
        folder["result"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("linked folder"),
        "{folder}"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
