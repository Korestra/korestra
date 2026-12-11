// SPDX-License-Identifier: Apache-2.0
//! What agents reported, and what answers it:
//! - a long read that came back at the same offset — every GitHub text read
//!   pages through `more`;
//! - a board's configuration or saved filter that could not be read —
//!   `jira_read_board`;
//! - a problem found in a pull request that was filed as `other` — a
//!   `finding` kind that names its items;
//! - ideas for features and for connectors, from the project agent and from
//!   chat — `feature`, `connector`, and chat's own `give_feedback`.
//!
//! A scripted model drives the real loop, tools and ledger; a stand-in
//! answers for the providers.

use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::chat::{chat_turn, ChatInput};
use korestra_api::project_agent::{run_project_agent, AgentRunReport, RunOptions};
use korestra_storage::policy::SourceScope;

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

fn results_of(prompt: &str, tool: &str) -> Vec<Value> {
    tool_results(prompt)
        .into_iter()
        .filter(|r| r["tool"] == tool)
        .map(|r| r["result"].clone())
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Every GitHub text read pages
// ---------------------------------------------------------------------------

/// Reads release v3.0 and workflow run 77 by following each reply's `more`
/// as the next call's arguments, until neither has one.
fn follows_more(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "github_read_release", "args": {"repo": "acme/api", "tag": "v3.0"}},
            {"tool": "github_read_workflow_run", "args": {"repo": "acme/api", "id": 77}}
        ]));
    }
    // Only the newest results: each `more` is followed once.
    let newest: Vec<Value> = messages_of(prompt)
        .into_iter()
        .rev()
        .find_map(|(_, c)| c.strip_prefix("TOOL_RESULTS_DATA: ").map(String::from))
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default();
    let next: Vec<Value> = newest
        .into_iter()
        .filter_map(|r| {
            let more = r["result"].get("more")?.clone();
            Some(json!({"tool": r["tool"], "args": more}))
        })
        .collect();
    if next.is_empty() || steps_so_far(prompt) > 8 {
        answer(json!([{"text": "Read.", "citation_ids": []}]))
    } else {
        tools(json!(next))
    }
}

#[tokio::test]
async fn a_long_release_and_workflow_run_are_read_to_their_end_through_more() {
    let f = fixture().await;
    let (svc, prompts) = model(follows_more);
    let live = FakeLive::default();
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("What is in release v3.0 and run 77?"),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    // The last prompt carries every result of the turn, in order.
    let last = sent.last().unwrap();
    let release = results_of(last, "github_read_release");
    let run = results_of(last, "github_read_workflow_run");
    assert!(release.len() >= 3, "three windows at least: {release:?}");
    let first = &release[0];
    assert_eq!(first["more"]["repo"], "acme/api", "{}", first["more"]);
    assert_eq!(first["more"]["tag"], "v3.0", "{}", first["more"]);
    let offsets: Vec<u64> = release
        .iter()
        .map(|r| r["part"]["offset"].as_u64().unwrap())
        .collect();
    assert!(
        offsets.windows(2).all(|w| w[1] > w[0]),
        "each window starts where the last ended: {offsets:?}"
    );
    let text: String = release
        .iter()
        .map(|r| r["text"].as_str().unwrap_or_default())
        .collect();
    assert!(text.contains("- change 1: regional"), "the start");
    assert!(text.contains("RELEASE-END-MARKER"), "and the end");
    assert!(release.last().unwrap().get("more").is_none());
    assert_eq!(
        release.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(),
        vec![first["id"].clone(); release.len()],
        "one item, read in parts"
    );

    assert!(run.len() >= 2, "{run:?}");
    assert_eq!(run[0]["more"]["id"], "77", "{}", run[0]["more"]);
    let run_text: String = run
        .iter()
        .map(|r| r["text"].as_str().unwrap_or_default())
        .collect();
    assert!(
        run_text.contains("step 12 of job 40"),
        "the last job's steps"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// 2. A Jira board's definition
// ---------------------------------------------------------------------------

fn reads_boards(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "jira_read_board", "args": {"id": 236}},
            {"tool": "jira_read_board", "args": {"id": "237"}},
            {"tool": "jira_read_board", "args": {"id": "no-such"}}
        ])),
        _ => answer(json!([{"text": "Read.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn a_board_reads_as_its_filter_jql_columns_and_project_and_shared_mode_keeps_to_the_links() {
    let f = fixture().await;
    let live = FakeLive::default();
    // Local mode: the owner's own token reads any board.
    let (svc, prompts) = model(reads_boards);
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &input("What does board 236 cover?"),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert!(
        messages_of(&sent[0])[0].1.contains("jira_read_board"),
        "offered"
    );
    let boards = results_of(&sent[1], "jira_read_board");
    let text = boards[0]["text"].as_str().unwrap_or_default();
    for needle in [
        "NPO board",
        "scrum",
        "PAY",
        "filter 555",
        "NPO all work",
        "project = PAY AND component in (NPO, Refunds) ORDER BY Rank ASC",
        "fixVersion in unreleasedVersions()",
        "To Do: Open, Reopened",
        "jira_search",
    ] {
        assert!(text.contains(needle), "{needle:?} in {text}");
    }
    assert!(boards[0]["id"].as_str().unwrap().starts_with('L'));
    assert!(boards[1]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("Other team"));
    assert!(
        boards[2]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("not a board id"),
        "{}",
        boards[2]
    );

    // Shared mode: only a board in a linked project (PAY), never another.
    let shared = SourceScope {
        tenant: f.ctx.tenant_id,
        project: f.project,
        principal: f.ctx.principal_id,
        sources: vec![f.jira_source],
        policy_epoch: 1,
    };
    let (svc, prompts) = model(reads_boards);
    chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), Some(shared)),
        &input("What does board 236 cover?"),
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let boards = results_of(&sent[1], "jira_read_board");
    assert!(boards[0]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("NPO board"));
    let refused = boards[1]["error"].as_str().unwrap_or_default();
    assert!(
        refused.contains("OPS") && refused.contains("not one of the project's"),
        "{}",
        boards[1]
    );
    assert!(boards[1].get("text").is_none(), "nothing of it is shown");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// 3. Findings, ideas and connectors from the project agent
// ---------------------------------------------------------------------------

fn options(notifier: bool) -> RunOptions {
    RunOptions {
        trigger: "manual",
        instruction: None,
        max_steps: 4,
        auto_publish: true,
        shared: false,
        notifier: notifier.then(|| {
            std::sync::Arc::new(korestra_api::notify::InAppOnly::new("off"))
                as std::sync::Arc<dyn korestra_api::notify::Notifier>
        }),
        compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
        fresh_start: false,
        web: None,
    }
}

async fn run(f: &Fixture, svc: &korestra_model::ModelService, opts: RunOptions) -> AgentRunReport {
    let live = FakeLive::default();
    run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: svc,
            model_name: "fake",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        opts,
    )
    .await
    .unwrap()
}

fn reviews_a_pull_request(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "github_read_pull_request", "args": {"repo": "acme/api", "number": 7}}
        ])),
        1 => {
            let pr = results_of(prompt, "github_read_pull_request")[0]["id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            tools(json!([
                {"tool": "give_feedback", "args": {"kind": "finding", "target": "acme/api PR #7",
                    "items": [pr, "Lzzzzzzzz"],
                    "text": "PR #7 routes bulk enquiries to the regional desk in production while the \
                             spec says national. Please check before release."}},
                {"tool": "give_feedback", "args": {"kind": "feature",
                    "text": "Let the owner pin a pull request so each run re-reads it until merged."}},
                {"tool": "give_feedback", "args": {"kind": "connector", "target": "PagerDuty",
                    "text": "Connect PagerDuty: the incidents behind the desk outages are only there."}},
                {"tool": "give_feedback", "args": {"kind": "prompt", "target": "project-agent",
                    "text": "Tell the agent to read a pull request's review comments before its diff: \
                             the reasons are there."}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

async fn feedback(f: &Fixture) -> Value {
    let (status, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/agent/feedback", f.project.as_uuid()),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    body
}

#[tokio::test]
async fn a_finding_names_the_items_it_rests_on_and_is_counted_and_notified_apart() {
    let f = fixture().await;
    let (svc, prompts) = model(reviews_a_pull_request);
    let report = run(&f, &svc, options(true)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let first = prompts.lock().unwrap()[0].clone();
    for kind in ["finding", "feature", "connector", "prompt"] {
        assert!(first.contains(kind), "the tool guide names {kind}");
    }
    let given = results_of(&prompts.lock().unwrap()[2], "give_feedback");
    assert!(given.iter().all(|g| g["recorded"] == true), "{given:?}");

    let body = feedback(&f).await;
    assert_eq!(body["findings"], 1, "{body}");
    let items = body["feedback"].as_array().unwrap();
    let finding = items.iter().find(|x| x["kind"] == "finding").unwrap();
    assert_eq!(finding["origin"], "agent");
    let cited = finding["items"].as_array().unwrap();
    assert_eq!(
        cited.len(),
        1,
        "an id this run did not hand out is dropped: {cited:?}"
    );
    assert_eq!(cited[0]["url"], "https://github.com/acme/api/pull/7");
    assert!(cited[0]["locator"]
        .as_str()
        .unwrap_or_default()
        .contains("acme/api"));
    assert!(items.iter().any(|x| x["kind"] == "feature"));
    assert!(items
        .iter()
        .any(|x| x["kind"] == "prompt" && x["target"] == "project-agent"));
    assert!(items
        .iter()
        .any(|x| x["kind"] == "connector" && x["target"] == "PagerDuty"));
    // Findings come first in the list.
    assert_eq!(items[0]["kind"], "finding", "{items:?}");

    // The owner is told there is a finding — a count, never its words.
    let (status, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/notifications", f.project.as_uuid()),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let latest = &body["items"][0];
    assert_eq!(latest["counts"]["findings"], 1, "{latest}");
    let words = format!("{} {}", latest["title"], latest["body"]);
    assert!(words.contains("1 finding"), "{words}");
    assert!(!words.contains("regional"), "no feedback text: {words}");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn gives_six_findings_and_a_need(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => {
            let mut calls: Vec<Value> = (1..=6)
                .map(|i| {
                    json!({"tool": "give_feedback",
                                "args": {"kind": "finding", "text": format!("Finding number {i}")}})
                })
                .collect();
            calls.push(json!({"tool": "give_feedback",
                              "args": {"kind": "access", "text": "Need acme/billing"}}));
            tools(json!(calls))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

#[tokio::test]
async fn findings_have_their_own_five_a_run_beside_the_needs_and_ideas() {
    let f = fixture().await;
    let (svc, prompts) = model(gives_six_findings_and_a_need);
    run(&f, &svc, options(false)).await;
    let given = results_of(&prompts.lock().unwrap()[1], "give_feedback");
    assert_eq!(
        given.iter().filter(|g| g["recorded"] == true).count(),
        6,
        "five findings and the need: {given:?}"
    );
    assert!(given[5]["error"]
        .as_str()
        .unwrap_or_default()
        .contains("5 findings"));
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// 4. Chat gives feedback too — local mode only
// ---------------------------------------------------------------------------

fn chat_gives_an_idea(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "give_feedback", "args": {"kind": "connector", "target": "Google Drive",
                "text": "The person asked about the desk rota, which lives in Google Drive."}},
            {"tool": "give_feedback", "args": {"kind": "prompt", "target": "chat-agent",
                "text": "Say in the chat rules that a rota question needs the people search first."}},
            {"tool": "give_feedback", "args": {"kind": "tool", "text": "A third one"}}
        ])),
        _ => answer(json!([{"text": "Noted.", "citation_ids": []}])),
    }
}

#[tokio::test]
async fn chat_gives_feedback_in_local_mode_and_not_in_a_shared_organization() {
    let f = fixture().await;
    let live = FakeLive::default();
    let chat = Uuid::new_v4();
    let (svc, prompts) = model(chat_gives_an_idea);
    let mut local = turn(&f, Some((&svc, "fake")), Some(&live), None);
    local.feedback_chat = Some(chat);
    chat_turn(local, &input("Who is on the desk rota?"))
        .await
        .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert!(messages_of(&sent[0])[0].1.contains("- give_feedback {"));
    let given = results_of(&sent[1], "give_feedback");
    assert_eq!(given[0]["recorded"], true, "{given:?}");
    assert_eq!(given[1]["recorded"], true, "{given:?}");
    assert!(
        given[2]["error"].as_str().unwrap_or_default().contains("2"),
        "two a turn: {given:?}"
    );
    let body = feedback(&f).await;
    let items = body["feedback"].as_array().unwrap();
    let drive = items.iter().find(|x| x["kind"] == "connector").unwrap();
    assert_eq!(drive["origin"], "chat");
    assert_eq!(drive["chat_id"], json!(chat));
    assert_eq!(drive["target"], "Google Drive");
    assert!(items
        .iter()
        .any(|x| x["kind"] == "prompt" && x["origin"] == "chat"));

    // A shared organization's chat has no such tool.
    let shared = SourceScope {
        tenant: f.ctx.tenant_id,
        project: f.project,
        principal: f.ctx.principal_id,
        sources: vec![f.jira_source],
        policy_epoch: 1,
    };
    let (svc, prompts) = model(chat_gives_an_idea);
    let mut org = turn(&f, Some((&svc, "fake")), Some(&live), Some(shared));
    org.feedback_chat = None;
    chat_turn(org, &input("Who is on the desk rota?"))
        .await
        .unwrap();
    let sent = prompts.lock().unwrap().clone();
    // The rules name the tool "when it is offered"; the tool list does not.
    assert!(!messages_of(&sent[0])[0].1.contains("- give_feedback {"));
    let given = results_of(&sent[1], "give_feedback");
    assert!(given[0]["error"]
        .as_str()
        .unwrap_or_default()
        .contains("not an available tool"));
    assert_eq!(
        feedback(&f).await["feedback"].as_array().unwrap().len(),
        2,
        "nothing more recorded"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn agent_and_chat_can_list_and_resolve_open_feedback() {
    let f = fixture().await;
    // Seed two open feedback rows: one finding and one access need.
    let scope = korestra_api::ProjectScope::new(*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    let (finding_id, _) = korestra_api::agent_feedback::give(
        &f.pg.pool,
        scope,
        korestra_api::agent_feedback::Giver::Run(Uuid::new_v4()),
        "finding",
        "PR #7 routes bulk enquiries to the regional desk.",
        "acme/api PR #7",
        vec![],
    )
    .await
    .unwrap();
    let (access_id, _) = korestra_api::agent_feedback::give(
        &f.pg.pool,
        scope,
        korestra_api::agent_feedback::Giver::Run(Uuid::new_v4()),
        "access",
        "Need read access to acme/billing.",
        "acme/billing",
        vec![],
    )
    .await
    .unwrap();

    // Project agent sees IDs under FEEDBACK YOU GAVE BEFORE and resolves the finding.
    fn agent_resolves_finding(prompt: &str) -> String {
        match steps_so_far(prompt) {
            0 => {
                let id = prompt
                    .lines()
                    .find(|l| l.contains("[finding]"))
                    .and_then(|l| l.trim().strip_prefix("- "))
                    .and_then(|l| l.split_whitespace().next())
                    .unwrap_or("")
                    .to_string();
                tools(json!([
                    {"tool": "resolve_feedback", "args": {"id": id, "status": "done", "reason": "Merged fix"}}
                ]))
            }
            _ => tools(json!([{"tool": "finish", "args": {"summary": "checked"}}])),
        }
    }
    let (svc, prompts) = model(agent_resolves_finding);
    let report = run(&f, &svc, options(false)).await;
    assert_eq!(report.status, "done", "{report:?}");
    let first = prompts.lock().unwrap()[0].clone();
    assert!(
        first.contains(&finding_id.to_string()),
        "open feedback lines include ids: {first}"
    );
    assert!(first.contains("- resolve_feedback {"));
    let resolved = results_of(&prompts.lock().unwrap()[1], "resolve_feedback");
    assert_eq!(resolved[0]["resolved"], true, "{resolved:?}");
    assert_eq!(resolved[0]["status"], "done", "{resolved:?}");

    // Chat in local mode lists remaining open feedback and dismisses the access item.
    fn chat_lists_and_dismisses(prompt: &str) -> String {
        match steps_so_far(prompt) {
            0 => tools(json!([{"tool": "list_feedback", "args": {}}])),
            1 => {
                let id = results_of(prompt, "list_feedback")[0]["feedback"][0]["id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                tools(json!([
                    {"tool": "resolve_feedback", "args": {"id": id, "status": "dismissed"}}
                ]))
            }
            _ => answer(json!([{"text": "Closed.", "citation_ids": []}])),
        }
    }
    let (svc, prompts) = model(chat_lists_and_dismisses);
    let live = FakeLive::default();
    let mut local = turn(&f, Some((&svc, "fake")), Some(&live), None);
    local.feedback_chat = Some(Uuid::new_v4());
    chat_turn(local, &input("Re-check open feedback"))
        .await
        .unwrap();
    let sent = prompts.lock().unwrap().clone();
    let listed = results_of(&sent[1], "list_feedback");
    assert_eq!(listed[0]["open"], 1, "{listed:?}");
    assert_eq!(listed[0]["feedback"][0]["id"], json!(access_id));
    let closed = results_of(&sent[2], "resolve_feedback");
    assert_eq!(closed[0]["resolved"], true, "{closed:?}");
    assert_eq!(closed[0]["status"], "dismissed", "{closed:?}");

    let body = feedback(&f).await;
    assert_eq!(body["open"], 0, "{body}");
    assert_eq!(body["findings"], 0, "{body}");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
