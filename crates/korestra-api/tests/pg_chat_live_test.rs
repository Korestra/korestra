// SPDX-License-Identifier: Apache-2.0
//! The chat agent reading the project's systems live,
//! on a real ledger.
//!
//! The fake provider answers anything it is asked — pages in other spaces,
//! issues in other projects, direct messages — so what these tests hold is the
//! agent's own boundary: only what each source is configured to collect, only
//! sources in the caller's scope, never a DM, never a secret-bearing path,
//! never a credential line, and a stored reply that rests on a live read is
//! withdrawn when its source leaves scope.

use serde_json::json;

use korestra_api::chat::{chat_turn, ChatInput, CitedRef, HistoryEntry};
use korestra_storage::policy::SourceScope;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn input(message: &str, history: Vec<HistoryEntry>) -> ChatInput {
    ChatInput {
        message: message.into(),
        history,
        include_sources: true,
        include_pending: false,
    }
}

/// Reads across every system, inside and outside the boundaries, then cites
/// what it was given.
fn wide_reader(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "github_read_file", "args": {"path": "auth/token.js"}},
            {"tool": "github_read_file", "args": {"path": ".env"}},
            {"tool": "confluence_read_page", "args": {"id": "999"}},
            {"tool": "confluence_read_page", "args": {"id": "123"}}
        ])),
        1 => tools(json!([
            {"tool": "jira_read_issue", "args": {"key": "SEC-1"}},
            {"tool": "jira_read_issue", "args": {"key": "pay-7"}},
            {"tool": "slack_read_channel", "args": {"channel": "D9"}},
            {"tool": "slack_read_channel", "args": {}}
        ])),
        _ => {
            let ids: Vec<String> = [
                "auth/token.js",
                "CONFLUENCE-LIVE-MARKER",
                "JIRA-LIVE-MARKER",
                "SLACK-LIVE-MARKER",
            ]
            .iter()
            .map(|n| {
                id_with(prompt, n)
                    .unwrap_or_else(|| panic!("{n} was read: {:?}", tool_results(prompt)))
            })
            .collect();
            answer(
                json!([{"text": "Tokens expire after an hour everywhere.", "citation_ids": ids}]),
            )
        }
    }
}

fn searcher(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "confluence_search", "args": {"query": "token"}},
            {"tool": "jira_search", "args": {"query": "token"}},
            {"tool": "github_search_code", "args": {"query": "jwt.sign"}},
            {"tool": "github_recent_commits", "args": {"limit": "5"}}
        ]));
    }
    let commit = id_with(prompt, "GITHUB-LIVE-MARKER").expect("a commit was read");
    answer(json!([{"text": "The signing key was rotated.", "citation_ids": [commit]}]))
}

fn github_probe(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "github_read_file", "args": {"path": "auth/token.js"}},
            {"tool": "jira_search", "args": {"query": "token"}},
            {"tool": "slack_read_channel", "args": {}}
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

#[tokio::test]
async fn live_tools_read_only_inside_the_configured_boundaries() {
    let f = fixture().await;
    let (svc, prompts) = model(wide_reader);
    let live = FakeLive::default();
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("How long do tokens last?", vec![]),
    )
    .await
    .unwrap();

    assert_eq!(
        live.called(),
        vec![
            "github_tree acme/api",
            "github_file acme/api live123abcdef auth/token.js",
            // A page id can belong to any space: fetched, checked, refused.
            "confluence_page 999",
            "confluence_page 123",
            // Its attached files, listed with its first part.
            "files_of confluence 123",
            // Another project's key is refused before any request.
            "jira_issue PAY-7",
            "files_of jira PAY-7",
            // The owner's DM, with the owner's own account
            //  — never the bot's.
            "slack_history D9 50 as-user",
            "slack_history C1 50",
        ],
        "the secret-bearing path and SEC-1 never reached a provider"
    );
    let sent = prompts.lock().unwrap().clone();
    for p in &sent {
        for leak in ["HR-SECRET-MARKER", "SEC-MARKER", "hunter2"] {
            assert!(!p.contains(leak), "{leak} reached the model");
        }
    }
    let last = sent.last().unwrap();
    for read in [
        "CONFLUENCE-LIVE-MARKER",
        "JIRA-LIVE-MARKER",
        "SLACK-LIVE-MARKER",
    ] {
        assert!(last.contains(read), "{read} was read");
    }
    let refusals: Vec<String> = reply
        .steps
        .iter()
        .map(|s| format!("{} {}", s.tool, s.outcome))
        .collect();
    for expected in [
        "github_read_file .env is a secret-bearing path and is never read",
        "confluence_read_page page 999 is outside this project's Confluence spaces",
        "jira_read_issue SEC-1 is outside this project's Jira projects",
    ] {
        assert!(
            refusals.iter().any(|r| r.starts_with(expected)),
            "{refusals:?}"
        );
    }

    let cites = &reply.sections[0].citations;
    assert_eq!(cites.len(), 4, "{cites:?}");
    assert!(cites.iter().all(|c| c.kind == "live"));
    let by_label: Vec<(String, Option<uuid::Uuid>)> = cites
        .iter()
        .map(|c| (c.label.clone(), c.source_id))
        .collect();
    assert_eq!(
        by_label,
        vec![
            ("live · github".into(), Some(f.github_source)),
            ("live · confluence".into(), Some(f.confluence_source)),
            ("live · jira".into(), Some(f.jira_source)),
            ("live · slack".into(), Some(f.slack_source)),
        ]
    );
    assert!(cites[0].locator.contains("auth/token.js @ live123"));
    // Each live citation links to the original.
    assert!(
        cites[0]
            .source_url
            .as_deref()
            .is_some_and(|u| u.starts_with("https://github.com/") && u.ends_with("auth/token.js")),
        "{:?}",
        cites[0].source_url
    );
    assert_eq!(cites[0].source_provider.as_deref(), Some("github"));
    assert!(cites[3]
        .source_url
        .as_deref()
        .is_some_and(|u| u.contains("slack.com/")));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn searches_stay_inside_the_configured_boundaries() {
    let f = fixture().await;
    let (svc, prompts) = model(searcher);
    let live = FakeLive::default();
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("What changed about the signing key?", vec![]),
    )
    .await
    .unwrap();
    assert!(live
        .called()
        .contains(&"confluence_search ENG token".to_string()));
    assert!(live.called().contains(&"jira_search PAY token".to_string()));
    assert!(live
        .called()
        .contains(&"github_commits acme/api 5".to_string()));
    let sent = prompts.lock().unwrap().clone();
    let results = tool_results(&sent[1]);
    let pages = results[0]["result"]["pages"].as_array().unwrap();
    assert_eq!(
        pages.len(),
        1,
        "a hit from another space is dropped: {pages:?}"
    );
    let issues = results[1]["result"]["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 1, "a hit from another project is dropped");
    assert!(sent
        .iter()
        .all(|p| !p.contains("HR-HIT-MARKER") && !p.contains("SEC-HIT-MARKER")));
    assert_eq!(reply.sections[0].citations[0].kind, "live");
    assert!(reply.sections[0].citations[0]
        .locator
        .contains("commit c0ffee1"));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn live_tools_follow_scope_and_credentials() {
    let f = fixture().await;
    let slack_only = SourceScope {
        tenant: f.ctx.tenant_id,
        project: f.project,
        principal: f.ctx.principal_id,
        sources: vec![f.slack_source],
        policy_epoch: 1,
    };
    let (svc, prompts) = model(github_probe);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), Some(slack_only)),
        &input("Where is the token signed?", vec![]),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let system = &messages_of(&sent[0])[0].1;
    assert!(system.contains("slack_read_channel"));
    assert!(
        !system.contains("github_") && !system.contains("jira_") && !system.contains("confluence_")
    );
    let results = tool_results(&sent[1]);
    assert!(results[0]["result"]["error"]
        .as_str()
        .unwrap()
        .contains("not an available tool"));
    assert!(results[1]["result"]["error"]
        .as_str()
        .unwrap()
        .contains("not an available tool"));
    assert_eq!(live.called(), vec!["slack_history C1 50"]);

    // No Atlassian credentials: no Jira or Confluence tools, even in scope.
    let (svc, prompts) = model(github_probe);
    let no_atlassian = FakeLive {
        unavailable: vec!["jira", "confluence"],
        ..Default::default()
    };
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&no_atlassian), None),
        &input("Where is the token signed?", vec![]),
    )
    .await
    .unwrap();
    let system = &messages_of(&prompts.lock().unwrap()[0])[0].1;
    assert!(system.contains("github_read_file") && !system.contains("jira_search"));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_reply_resting_on_a_live_read_is_withdrawn_when_its_source_leaves_scope() {
    let f = fixture().await;
    let history = vec![
        HistoryEntry {
            role: "user".into(),
            text: "Where is the token signed?".into(),
            citations: vec![],
        },
        HistoryEntry {
            role: "assistant".into(),
            text: "In auth/token.js. LIVE-ANSWER-MARKER".into(),
            citations: vec![CitedRef {
                kind: "live".into(),
                id: f.github_source,
            }],
        },
    ];
    let slack_only = SourceScope {
        tenant: f.ctx.tenant_id,
        project: f.project,
        principal: f.ctx.principal_id,
        sources: vec![f.slack_source],
        policy_epoch: 1,
    };
    let (svc, prompts) = model(|_| "Understood.".into());
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), None, Some(slack_only)),
        &input("And then?", history.clone()),
    )
    .await
    .unwrap();
    assert_eq!(reply.withdrawn_turns, vec![1]);
    assert!(prompts
        .lock()
        .unwrap()
        .iter()
        .all(|p| !p.contains("LIVE-ANSWER-MARKER")));

    let (svc, _) = model(|_| "Understood.".into());
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input("And then?", history),
    )
    .await
    .unwrap();
    assert!(reply.withdrawn_turns.is_empty(), "in scope, it stands");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
