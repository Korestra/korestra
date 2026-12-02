// SPDX-License-Identifier: Apache-2.0
//! Every Slack read tool pages,
//! on a real ledger: a channel's older messages
//! (`before`), a thread's later replies (`after`), the next page of search
//! results (`page`) and of the conversation list (`offset`) — and each reply
//! says where the next page starts; the project agent's `store_items` keeps
//! a conversation page by page the same way.

use serde_json::json;

use korestra_api::chat::{chat_turn, ChatInput};
use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn paging(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C1", "limit": 1}},
            {"tool": "slack_search", "args": {"query": "release", "page": 2}},
            {"tool": "slack_list_conversations", "args": {"offset": 1}},
            {"tool": "slack_read_thread", "args": {"channel": "C777", "ts": "5.5", "after": "5.6"}}
        ])),
        1 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C1", "limit": 1, "before": "1.1"}}
        ])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    }
}

/// A member's chat borrowing the project's Slack account (shared mode): DMs
/// are checked and refused there.
fn lent_account(f: &Fixture) -> korestra_api::settings::ProjectScope {
    korestra_api::settings::ProjectScope::team(
        *f.ctx.tenant_id.as_uuid(),
        Some(*f.project.as_uuid()),
        Some(*f.ctx.principal_id.as_uuid()),
        std::collections::HashMap::from([
            (
                "SLACK_PROJECT_USER_TOKEN".to_string(),
                "xoxp-admin".to_string(),
            ),
            ("KORESTRA_CONNECTOR_SLACK".to_string(), "on".to_string()),
        ]),
    )
}

#[tokio::test]
async fn every_slack_read_tool_pages_and_says_where_the_next_page_starts() {
    let f = fixture().await;
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"auth": "user", "include_dms": true}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let (svc, prompts) = model(paging);
    let live = FakeLive::default();
    // A member's chat with the project's account: its lists hold no DM.
    korestra_api::settings::scoped(
        lent_account(&f),
        chat_turn(
            turn(&f, Some((&svc, "fake")), Some(&live), None),
            &ChatInput {
                message: "Read all of the eng channel.".into(),
                history: vec![],
                include_sources: true,
                include_pending: false,
            },
        ),
    )
    .await
    .unwrap();

    let calls = live.called();
    let missing: Vec<&str> = [
        "slack_history C1 1 as-user",
        "slack_history C1 1 before=1.1 as-user",
        "slack_search release page=2",
        "slack_thread C777 5.5 after=5.6 as-user",
    ]
    .into_iter()
    .filter(|c| !calls.contains(&c.to_string()))
    .collect();
    assert!(missing.is_empty(), "not asked: {missing:?} in {calls:?}");

    let sent = prompts.lock().unwrap().clone();
    let system = &messages_of(&sent[0])[0].1;
    for arg in ["\"before\"", "\"after\"", "\"page\"", "\"offset\""] {
        assert!(system.contains(arg), "the tool guide names {arg}");
    }
    // What the first reads told the model about the next pages.
    let first = &messages_of(&sent[1]).last().unwrap().1.clone();
    for said in [
        // older messages of C1 continue before the one read
        "\"before\":\"1.1\"",
        // search page 2 of 3
        "\"pages\":3",
        // the 2 conversations a chat lists (never a DM), from the second
        "\"total\":2",
        "releases",
        // the thread goes on after the reply read
        "\"after\":\"5.7\"",
    ] {
        assert!(first.contains(said), "{said} in {first}");
    }
    assert!(
        !first.contains("\"name\":\"eng\""),
        "the first page of conversations was skipped: {first}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn keeper(prompt: &str) -> String {
    match prompt.matches("\"stored_items\"").count() {
        0 => tools(json!([{"tool": "store_items", "args": {"items": [
            {"slack_channel": "C1", "limit": 1}
        ]}}])),
        1 => tools(json!([{"tool": "store_items", "args": {"items": [
            {"slack_channel": "C1", "limit": 1, "before": "1.1"}
        ]}}])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

#[tokio::test]
async fn the_project_agent_keeps_a_conversation_page_by_page() {
    let f = fixture().await;
    let live = FakeLive::default();
    let (svc, prompts) = model(keeper);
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
    let calls = live.called();
    for asked in ["slack_history C1 1", "slack_history C1 1 before=1.1"] {
        assert!(calls.contains(&asked.to_string()), "{asked}: {calls:?}");
    }
    let told = prompts.lock().unwrap().join("\n");
    assert!(
        told.contains("\"more\":[{\"before\":\"1.1\",\"limit\":1,\"slack_channel\":\"C1\"}]"),
        "store_items said which item is the next page: {told}"
    );
    assert!(report.references_stored >= 1, "{report:?}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn discovered(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C404", "limit": 1}},
            {"tool": "slack_read_channel", "args": {"channel": "G555"}}
        ])),
        1 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C404", "limit": 1, "before": "4.2"}}
        ])),
        _ => answer(json!([{"text": "Done.", "citation_ids": []}])),
    }
}

/// An agent reported that a channel it discovered could be read once, and
/// that the next pages of `slack_read_channel` answered `channel_not_found`. Every read asked `conversations.info` (is it a DM?)
/// first; that call can fail where history reads. The kind is decided once a
/// turn, and when Slack's answer fails the reader's own conversation list
/// decides.
#[tokio::test]
async fn a_channel_slack_will_not_describe_is_still_read_page_by_page() {
    let f = fixture().await;
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"auth": "user"}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let (svc, prompts) = model(discovered);
    let live = FakeLive {
        kind_fails: vec!["C404", "G555"],
        ..Default::default()
    };
    // Not looking everywhere: a source with no channel list reads whatever
    // the account can, and a member's chat with the project's account asks
    // whether each conversation is a DM (its own account would not need to).
    let t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    korestra_api::settings::scoped(
        lent_account(&f),
        chat_turn(
            t,
            &ChatInput {
                message: "Read the staging release channel.".into(),
                history: vec![],
                include_sources: true,
                include_pending: false,
            },
        ),
    )
    .await
    .unwrap();

    let calls = live.called();
    for asked in [
        "slack_history C404 1 as-user",
        "slack_history C404 1 before=4.2 as-user",
    ] {
        assert!(calls.contains(&asked.to_string()), "{asked}: {calls:?}");
    }
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("slack_kind C404"))
            .count(),
        1,
        "asked once a turn: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("slack_history G555")),
        "a group DM the owner's list names is still not read without DMs: {calls:?}"
    );
    let sent = prompts.lock().unwrap().clone();
    let first = tool_results(&sent[1]);
    assert!(
        first[0]["result"]
            .to_string()
            .contains("PRIVATE-NEW-MARKER"),
        "{first:?}"
    );
    assert!(
        first[1]["result"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("are private"),
        "{first:?}"
    );
    let second = tool_results(&sent[2]);
    assert!(
        second[2]["result"]
            .to_string()
            .contains("PRIVATE-OLD-MARKER"),
        "{second:?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
