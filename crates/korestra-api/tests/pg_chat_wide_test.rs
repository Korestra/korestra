// SPDX-License-Identifier: Apache-2.0
//! Chat after project setup:
//!
//! * a turn starts from the project's description, links and memory document;
//! * in local mode the agent may read beyond the links — anything the owner's
//!   own tokens reach — every Slack channel the token can read included,
//!   and a DM or group DM only
//!   the person's, with their account
//!   — while secret-bearing paths stay out, and shared mode keeps the configured boundary (`pg_chat_live_test`).

use serde_json::json;

use korestra_api::chat::{chat_turn, ChatInput};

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

fn beyond(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "jira_read_issue", "args": {"key": "SEC-1"}},
            {"tool": "confluence_read_page", "args": {"id": "999"}},
            {"tool": "jira_search", "args": {"query": "token"}},
            {"tool": "slack_read_channel", "args": {"channel": "D9"}}
        ])),
        1 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C777"}},
            {"tool": "slack_list_conversations", "args": {}}
        ])),
        _ => {
            let ids: Vec<String> = ["SEC-MARKER", "HR-SECRET-MARKER"]
                .iter()
                .map(|n| id_with(prompt, n).unwrap_or_else(|| panic!("{n} was read")))
                .collect();
            answer(json!([{"text": "Both teams track token expiry.", "citation_ids": ids}]))
        }
    }
}

#[tokio::test]
async fn in_local_mode_the_agent_reads_beyond_the_links_unlinked_channels_and_own_dms_included() {
    let f = fixture().await;
    let (svc, prompts) = model(beyond);
    let live = FakeLive::default();
    let mut t = turn(&f, Some((&svc, "fake")), Some(&live), None);
    t.wide = true;
    let reply = chat_turn(t, &input("Who else tracks token expiry?"))
        .await
        .unwrap();
    let called = live.called();
    for expected in [
        "jira_issue SEC-1",
        "confluence_page 999",
        "jira_search  token",
    ] {
        assert!(
            called.contains(&expected.to_string()),
            "{expected}: {called:?}"
        );
    }
    // Looking everywhere reaches a channel no link names, read as the
    // person, and the whole list — not only what they are a member of; the
    // owner's own DM with the owner's own account.
    for expected in [
        "slack_history D9 50 as-user",
        "slack_history C777 50 as-user",
        "slack_all_conversations true",
    ] {
        assert!(
            called.contains(&expected.to_string()),
            "{expected}: {called:?}"
        );
    }
    let search = tool_results(&prompts.lock().unwrap()[1]);
    assert!(
        prompts.lock().unwrap().last().unwrap().contains("C888"),
        "the list holds channels the person is not a member of"
    );
    let issues = search[2]["result"]["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 2, "hits from every project: {issues:?}");
    let cites = &reply.sections[0].citations;
    assert_eq!(cites.len(), 2, "{reply:?}");
    assert_eq!(cites[0].source_id, Some(f.jira_source));
    assert_eq!(cites[1].source_id, Some(f.confluence_source));
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn outside(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "C777"}},
            {"tool": "jira_read_issue", "args": {"key": "SEC-1"}}
        ])),
        _ => answer(json!([{"text": "Nothing outside the links.", "citation_ids": []}])),
    }
}

/// Without wide reach (shared mode, or `KORESTRA_WIDE_SEARCH=off`) a channel or a
/// project the links do not name is refused before any request.
#[tokio::test]
async fn without_wide_reach_the_links_are_the_boundary() {
    let f = fixture().await;
    let (svc, _prompts) = model(outside);
    let live = FakeLive::default();
    let reply = chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("What did the releases channel say?"),
    )
    .await
    .unwrap();
    let called = live.called();
    assert!(
        !called
            .iter()
            .any(|c| c.starts_with("slack_history C777") || c.starts_with("jira_issue")),
        "{called:?}"
    );
    let refusals: Vec<String> = reply
        .steps
        .iter()
        .map(|s| format!("{} {}", s.tool, s.outcome))
        .collect();
    assert!(
        refusals
            .iter()
            .any(|r| r.starts_with("slack_read_channel C777 is not one of this project's Slack")),
        "{refusals:?}"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn first_answer(_prompt: &str) -> String {
    answer(json!([{"text": "Hello.", "citation_ids": []}]))
}

#[tokio::test]
async fn a_turn_starts_from_the_description_links_and_memory_document() {
    let f = fixture().await;
    sqlx::query("UPDATE projects SET description = $3 WHERE tenant_id = $1 AND id = $2")
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .bind("Token service for the payments web shop.")
        .execute(&f.pg.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind,
                                    label, created_at)
         VALUES ($1, $2, gen_random_uuid(), 'https://github.com/acme/api', 'github',
                 'acme/api', 'repository', 'GitHub repository acme/api', NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .execute(&f.pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO memory_documents (tenant_id, project_id, version, content, created_at)
         VALUES ($1, $2, 1, $3, NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind("# Overview\n- MEMORY-DOC-MARKER tokens expire hourly. [C:abcd1234]\n")
    .execute(&f.pg.pool)
    .await
    .unwrap();
    let (svc, prompts) = model(first_answer);
    chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input("What is this project?"),
    )
    .await
    .unwrap();
    let first = prompts.lock().unwrap()[0].clone();
    for expected in [
        "Token service for the payments web shop.",
        "GitHub repository acme/api",
        "MEMORY-DOC-MARKER",
    ] {
        assert!(
            first.contains(expected),
            "{expected} missing from:\n{first}"
        );
    }
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Shared mode: the memory document summarizes every approved claim, so a
/// caller limited to some sources starts a turn from only the lines whose
/// claims those sources support (the whole document once reached the model
/// for every caller).
#[tokio::test]
async fn a_scoped_turn_starts_only_from_memory_lines_its_sources_support() {
    let f = fixture().await;
    let short = f.claim.simple().to_string()[..8].to_string();
    sqlx::query(
        "INSERT INTO memory_documents (tenant_id, project_id, version, content, created_at)
         VALUES ($1, $2, 1, $3, NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(format!(
        "# Overview\n- SCOPED-IN-MARKER the JWT header. [C:{short}]\n- SCOPED-OUT-MARKER elsewhere. [C:ffff0000]\n"
    ))
    .execute(&f.pg.pool)
    .await
    .unwrap();
    let scope = |sources: Vec<uuid::Uuid>| korestra_storage::policy::SourceScope {
        tenant: f.ctx.tenant_id,
        project: f.project,
        principal: f.ctx.principal_id,
        sources,
        policy_epoch: 1,
    };
    // The approved claim rests on a Slack message.
    for (sources, sees_in) in [
        (vec![f.github_source], false),
        (vec![f.slack_source, f.github_source], true),
    ] {
        let (svc, prompts) = model(first_answer);
        chat_turn(
            turn(&f, Some((&svc, "fake")), None, Some(scope(sources.clone()))),
            &input("What is this project?"),
        )
        .await
        .unwrap();
        let first = prompts.lock().unwrap()[0].clone();
        assert_eq!(
            first.contains("SCOPED-IN-MARKER"),
            sees_in,
            "{sources:?}\n{first}"
        );
        assert!(!first.contains("SCOPED-OUT-MARKER"), "{first}");
    }
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// One chat message once cost about a dollar: its first call was already
/// ~120k tokens. The memory document is sent with every
/// call of every turn; only its beginning is now (`KORESTRA_CHAT_BRIEF_TOKENS`,
/// 15 000 by default), and the model is told search_memory finds the rest.
#[tokio::test]
async fn only_the_beginning_of_a_long_memory_document_is_sent_with_every_call() {
    let f = fixture().await;
    let line = "- Refunds are reconciled nightly from the bank file, then posted. [C:abcd1234]\n";
    let doc = format!(
        "# Overview\n- DOC-START-MARKER the payments shop. [C:abcd1234]\n{}- DOC-END-MARKER last line. [C:abcd1234]\n",
        line.repeat(2_000)
    );
    sqlx::query(
        "INSERT INTO memory_documents (tenant_id, project_id, version, content, created_at)
         VALUES ($1, $2, 1, $3, NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(&doc)
    .execute(&f.pg.pool)
    .await
    .unwrap();
    let (svc, prompts) = model(first_answer);
    chat_turn(
        turn(&f, Some((&svc, "fake")), None, None),
        &input("What is this project?"),
    )
    .await
    .unwrap();
    let first = prompts.lock().unwrap()[0].clone();
    assert!(
        first.contains("DOC-START-MARKER"),
        "the document's beginning is sent"
    );
    assert!(
        !first.contains("DOC-END-MARKER"),
        "a long document is not sent whole with every call"
    );
    assert!(
        first.contains("search_memory finds"),
        "the model is told where the rest is"
    );
    let brief = first.split("PROJECT BRIEF").nth(1).unwrap_or_default();
    assert!(
        korestra_model::estimate_tokens(brief) < 17_000,
        "the brief stays near 15 000 tokens: {}",
        korestra_model::estimate_tokens(brief)
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
