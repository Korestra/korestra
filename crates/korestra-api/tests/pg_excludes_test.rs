// SPDX-License-Identifier: Apache-2.0
//! Places a project excludes are never read and never returned: a GitHub
//! repository, a Slack channel, DM or group DM, a Jira project or a Confluence
//! page or folder that a project admin excludes is not read by an agent, and
//! search tools return nothing from it.
//!
//! - the list is set from links or ids; a Jira filter is refused;
//! - a chat looking everywhere makes no API call for an excluded place and
//!   gets none back from any search or listing;
//! - what the project agent kept from a place before it was excluded is no
//!   longer found by the references search, and the agent cannot read it
//!   again.

use serde_json::{json, Value};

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

async fn exclude(f: &Fixture, entries: Value) -> (u16, Value) {
    let (status, body) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{}/excludes", f.project.as_uuid()),
        Some(json!({ "excludes": entries })),
    )
    .await;
    (status.as_u16(), body)
}

fn reads_excluded_places(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C777"}},
            {"tool": "github_read_file", "args": {"repo": "acme/api", "path": "auth/token.js"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}},
            {"tool": "confluence_read_page", "args": {"id": "123"}}
        ])),
        1 => tools(json!([
            {"tool": "slack_search", "args": {"query": "release"}},
            {"tool": "slack_list_conversations", "args": {}},
            {"tool": "jira_search", "args": {"query": "tokens"}},
            {"tool": "confluence_search", "args": {"query": "token"}}
        ])),
        _ => answer(json!([{"text": "Nothing could be read.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn excluded_places_are_never_read_listed_or_found() {
    let f = fixture().await;
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"auth": "user", "channels": ["C1"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();

    // A filter names a search, not a place.
    let (status, refused) = exclude(
        &f,
        json!(["https://acme.atlassian.net/issues/?filter=10001"]),
    )
    .await;
    assert_eq!(status, 422, "{refused}");

    let (status, saved) = exclude(
        &f,
        json!([
            "slack:C777",
            "acme/api",
            "https://acme.atlassian.net/browse/PAY-7",
            "SEC",
            "https://acme.atlassian.net/wiki/spaces/ENG/pages/123/Auth+design",
        ]),
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    let (status, listed) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/excludes", f.project.as_uuid()),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{listed}");
    let kinds: Vec<&str> = listed["excludes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "slack_channel",
            "repository",
            "jira_issue",
            "jira_project",
            "confluence_page"
        ],
        "{listed}"
    );

    let (svc, prompts) = model(reads_excluded_places);
    let live = FakeLive::default();
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.wide = true;
    chat_turn(t, &input("What happened with the release and the tokens?"))
        .await
        .unwrap();
    let calls = live.called();
    for never in [
        "slack_history C777",
        "github_file acme/api",
        "github_tree acme/api",
        "jira_issue PAY-7",
        "confluence_page 123",
    ] {
        assert!(
            !calls.iter().any(|c| c.starts_with(never)),
            "{never} was never called: {calls:?}"
        );
    }
    let sent = prompts.lock().unwrap().clone();
    let first = tool_results(&sent[1]);
    for refused in &first[0..4] {
        let error = refused["result"]["error"].as_str().unwrap_or("");
        assert!(error.contains("excluded"), "refused as excluded: {refused}");
    }
    let second = tool_results(&sent[2]);
    let found = second[4..8]
        .iter()
        .map(|r| r["result"].to_string())
        .collect::<Vec<_>>()
        .join("\n");
    for leak in [
        "SEARCH-CHANNEL-MARKER",
        "\"C777\"",
        "PAY-7",
        "SEC-HIT-MARKER",
        "Auth design",
    ] {
        assert!(!found.contains(leak), "{leak} came back: {found}");
    }
    assert!(found.contains("eng"), "the rest is still listed: {found}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn keeps_the_channel(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "slack_read_channel", "args": {"channel": "C1"}}])),
        // Once excluded, nothing was read: nothing to keep.
        1 => match id_with(prompt, "SLACK-LIVE-MARKER") {
            Some(channel) => tools(json!([
                {"tool": "store_reference", "args": {"ids": [channel], "why": "token expiry"}}
            ])),
            None => tools(json!([{"tool": "finish", "args": {"summary": "nothing to keep"}}])),
        },
        _ => tools(json!([{"tool": "finish", "args": {"summary": "kept it"}}])),
    }
}

fn searches_references(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "search_sources", "args": {"query": "token expiry hour"}}
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

fn options() -> RunOptions {
    RunOptions {
        trigger: "manual",
        instruction: None,
        max_steps: 5,
        auto_publish: true,
        shared: false,
        notifier: None,
        compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
        fresh_start: false,
        web: None,
    }
}

#[tokio::test]
async fn what_was_kept_from_a_place_is_not_found_once_it_is_excluded() {
    let f = fixture().await;
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"auth": "user", "channels": ["C1"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let live = FakeLive::default();
    let (svc, _) = model(keeps_the_channel);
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
        options(),
    )
    .await
    .unwrap();
    assert_eq!(report.references_stored, 1, "{report:?}");

    let search = || async {
        let (svc, prompts) = model(searches_references);
        chat_turn(
            turn(&f, Some((&svc, "fake")), Some(&live), None),
            &input("How long do tokens last?"),
        )
        .await
        .unwrap();
        let sent = prompts.lock().unwrap().clone();
        tool_results(&sent[1])[0]["result"].to_string()
    };
    assert!(
        search().await.contains("SLACK-LIVE-MARKER"),
        "found while the channel is not excluded"
    );

    let (status, saved) = exclude(&f, json!(["slack:C1"])).await;
    assert_eq!(status, 200, "{saved}");
    let found = search().await;
    assert!(
        !found.contains("SLACK-LIVE-MARKER"),
        "never found once excluded: {found}"
    );

    // The agent's next run cannot read it again.
    let before = live
        .called()
        .iter()
        .filter(|c| c.starts_with("slack_history C1"))
        .count();
    let (svc, _) = model(keeps_the_channel);
    let _ = run_project_agent(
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
    let after = live
        .called()
        .iter()
        .filter(|c| c.starts_with("slack_history C1"))
        .count();
    assert_eq!(before, after, "no read of C1: {:?}", live.called());

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
