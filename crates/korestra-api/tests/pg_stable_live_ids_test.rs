// SPDX-License-Identifier: Apache-2.0
//! Live items keep one id, reads say which part and which version they are,
//! whiteboards read as what they are, and the models' own web search is
//! offered only where Korestra may look beyond the links.
//!
//! The project agent's feedback: "GitHub PR #328
//! continuation and a Slack C0000000005 message both returned L1994 …
//! Earlier-run notes also refer to L1915 as a Jira story while this run
//! returned L1915 for a Slack message"; "Repeated jira_read_issue calls for
//! the same keys … returned materially different issue bodies"; whiteboards
//! "return resource not found".

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn options(max_steps: usize) -> RunOptions {
    RunOptions {
        trigger: "manual",
        instruction: None,
        max_steps,
        auto_publish: true,
        shared: false,
        notifier: None,
        compact_at: korestra_api::project_agent::COMPACT_REQUIRED,
        fresh_start: false,
        web: None,
    }
}

async fn run(
    f: &Fixture,
    respond: fn(&str) -> String,
    live: &FakeLive,
) -> (korestra_api::project_agent::AgentRunReport, Vec<String>) {
    let (svc, prompts) = model(respond);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        options(8),
    )
    .await
    .unwrap();
    let all = prompts.lock().unwrap().clone();
    (report, all)
}

/// Every tool result the agent was shown by its last step (a memory
/// document written after publication comes later).
fn results(prompts: &[String]) -> Vec<Value> {
    prompts
        .iter()
        .rev()
        .map(|p| tool_results(p))
        .find(|r| !r.is_empty())
        .unwrap_or_default()
}

fn is_stable_id(id: &str) -> bool {
    id.len() == 9
        && id.starts_with('L')
        && id[1..]
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
}

fn reader(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}},
            {"tool": "confluence_read_page", "args": {"id": "123"}},
            {"tool": "github_read_file", "args": {"repo": "acme/api", "path": "auth/token.js"}}
        ])),
        _ => {
            let jira = id_with(prompt, "JIRA-LIVE-MARKER").unwrap_or_default();
            let page = id_with(prompt, "CONFLUENCE-LIVE-MARKER").unwrap_or_default();
            let file = id_with(prompt, "jsonwebtoken").unwrap_or_default();
            tools(json!([{"tool": "finish", "args": {"summary": format!("{jira} {page} {file}")}}]))
        }
    }
}

#[tokio::test]
async fn a_live_item_has_the_same_id_in_every_run_and_no_two_items_share_one() {
    let f = fixture().await;
    let live = FakeLive::default();
    let (first, _) = run(&f, reader, &live).await;
    let (second, _) = run(&f, reader, &live).await;
    assert_eq!(first.status, "done", "{first:?}");
    let ids: Vec<&str> = first.summary.split(' ').collect();
    assert_eq!(ids.len(), 3, "{first:?}");
    assert!(ids.iter().all(|i| is_stable_id(i)), "{ids:?}");
    assert!(
        ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2],
        "three items, three ids: {ids:?}"
    );
    assert_eq!(
        second.summary, first.summary,
        "the same items have the same ids in the next run"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// PAY-9 is long; PAY-8 changes between reads. The agent keeps PAY-8, reads
/// PAY-9 on from where the first read stopped, reads PAY-8 again, and quotes
/// what it now says.
fn windows(prompt: &str) -> String {
    let results = tool_results(prompt);
    let pay8 = id_with(prompt, "PAY-8").unwrap_or_default();
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "jira_read_issue", "args": {"key": "PAY-9"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-8"}}
        ])),
        1 => {
            let offset = results
                .iter()
                .find_map(|r| r["result"]["more"]["offset"].as_u64())
                .unwrap_or(0);
            tools(json!([
                {"tool": "store_reference", "args": {"id": pay8, "why": "the refund schedule"}},
                {"tool": "jira_read_issue", "args": {"key": "PAY-9", "offset": offset}},
                {"tool": "jira_read_issue", "args": {"key": "PAY-8"}}
            ]))
        }
        2 => tools(json!([{"tool": "propose_memory", "args": {
            "statement": "Refunds are reconciled daily.",
            "subject": "refunds", "predicate": "reconciliation", "value": "daily",
            "kind": "requirement",
            "evidence": [{"id": pay8, "quote": "refunds are reconciled daily"}]}}])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

#[tokio::test]
async fn a_long_item_is_read_in_parts_and_a_changed_one_says_so_and_is_quoted_as_read() {
    let f = fixture().await;
    let live = FakeLive::default();
    let (report, prompts) = run(&f, windows, &live).await;
    assert_eq!(report.status, "done", "{report:?}");
    let shown = results(&prompts);
    let pay9: Vec<&Value> = shown
        .iter()
        .filter(|r| r["args"]["key"] == "PAY-9")
        .map(|r| &r["result"])
        .collect();
    assert_eq!(pay9.len(), 2, "{shown:?}");
    assert!(pay9[0]["more"]["offset"].as_u64().is_some(), "{}", pay9[0]);
    assert_eq!(pay9[0]["part"]["offset"], 0, "{}", pay9[0]);
    assert!(
        pay9[0]["part"]["characters"].as_u64().unwrap_or(0) > 8_000,
        "the whole size is said: {}",
        pay9[0]
    );
    assert!(
        pay9[1]["text"]
            .as_str()
            .unwrap_or("")
            .contains("PAY9-TAIL-MARKER"),
        "the second part reaches the end: {}",
        pay9[1]
    );
    assert_eq!(pay9[0]["id"], pay9[1]["id"], "one item, one id");
    let pay8: Vec<&Value> = shown
        .iter()
        .filter(|r| r["args"]["key"] == "PAY-8")
        .map(|r| &r["result"])
        .collect();
    assert_eq!(pay8.len(), 2, "{shown:?}");
    assert!(pay8[0].get("changed_since_earlier_read").is_none());
    assert!(
        pay8[1]["changed_since_earlier_read"].is_string(),
        "a re-read that changed says so: {}",
        pay8[1]
    );
    assert_eq!(
        report.proposals, 1,
        "the quote from the version just read is accepted: {report:?}"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn whiteboard(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "confluence_read_page", "args": {"id": "95"}},
            {"tool": "confluence_list_children", "args": {"id": "95"}}
        ])),
        1 => {
            let board = id_with(prompt, "WHITEBOARD-MARKER").unwrap_or_default();
            tools(
                json!([{"tool": "store_reference", "args": {"id": board, "why": "the orchestrator board"}}]),
            )
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

#[tokio::test]
async fn a_whiteboard_is_read_as_what_it_is_and_can_be_kept() {
    let f = fixture().await;
    let live = FakeLive::default();
    let (report, prompts) = run(&f, whiteboard, &live).await;
    assert_eq!(report.status, "done", "{report:?}");
    let shown = results(&prompts);
    let read = shown
        .iter()
        .find(|r| r["tool"] == "confluence_read_page")
        .map(|r| r["result"].clone())
        .unwrap_or_default();
    assert!(is_stable_id(read["id"].as_str().unwrap_or("")), "{read}");
    assert_eq!(read["type"], "whiteboard", "{read}");
    let text = read["text"].as_str().unwrap_or("");
    assert!(text.contains("WHITEBOARD-MARKER"), "{read}");
    assert!(
        read["note"]
            .as_str()
            .unwrap_or("")
            .contains("does not give"),
        "says what cannot be read: {read}"
    );
    let listed = shown
        .iter()
        .find(|r| r["tool"] == "confluence_list_children")
        .map(|r| r["result"].clone())
        .unwrap_or_default();
    assert_eq!(listed["type"], "whiteboard", "{listed}");
    assert_eq!(report.references_stored, 1, "{report:?}");
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// Records whether each call may search the web, and finishes at once.
struct WebProbe {
    seen: Arc<Mutex<Vec<bool>>>,
    reply: fn(&str) -> String,
}

#[async_trait::async_trait]
impl korestra_model::Provider for WebProbe {
    fn model_id(&self) -> String {
        "web-probe".into()
    }
    async fn complete(
        &self,
        prompt: String,
    ) -> Result<korestra_model::ProviderResponse, korestra_model::ProviderFailure> {
        self.seen.lock().unwrap().push(false);
        Ok(korestra_model::ProviderResponse {
            text: (self.reply)(&prompt),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
    async fn complete_messages_with(
        &self,
        messages: Vec<korestra_model::AgentMessage>,
        _sink: Option<korestra_model::StreamSink>,
        call: korestra_model::CallOptions,
    ) -> Result<korestra_model::ProviderResponse, korestra_model::ProviderFailure> {
        self.seen.lock().unwrap().push(call.web_search);
        let prompt = messages
            .iter()
            .map(|m| m.content.clone())
            .collect::<Vec<_>>()
            .join("\n\n");
        Ok(korestra_model::ProviderResponse {
            text: (self.reply)(&prompt),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

fn finish_now(_: &str) -> String {
    tools(json!([{"tool": "finish", "args": {"summary": "nothing to do"}}]))
}

fn answer_now(_: &str) -> String {
    answer(json!([{"text": "Nothing recorded yet.", "citation_ids": []}]))
}

async fn agent_asks_web(f: &Fixture, mode: &str) -> Vec<bool> {
    sqlx::query("UPDATE projects SET search_mode = $3 WHERE tenant_id = $1 AND id = $2")
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(f.project.as_uuid())
        .bind(mode)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let svc = korestra_model::ModelService::new(
        Box::new(WebProbe {
            seen: seen.clone(),
            reply: finish_now,
        }),
        u64::MAX,
    );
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
        options(3),
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    let seen = seen.lock().unwrap().clone();
    seen
}

#[tokio::test]
async fn web_search_is_offered_to_chat_and_to_an_agent_that_may_look_everywhere_only() {
    let f = fixture().await;
    // Local mode, KORESTRA_WEB_SEARCH unset: on.
    std::env::remove_var("KORESTRA_WEB_SEARCH");
    let links = agent_asks_web(&f, "links").await;
    assert!(
        !links.is_empty() && links.iter().all(|w| !w),
        "only the links: {links:?}"
    );
    let dynamic = agent_asks_web(&f, "dynamic").await;
    assert!(
        !dynamic.is_empty() && dynamic.iter().all(|w| *w),
        "everywhere: {dynamic:?}"
    );

    let seen = Arc::new(Mutex::new(Vec::new()));
    let svc = korestra_model::ModelService::new(
        Box::new(WebProbe {
            seen: seen.clone(),
            reply: answer_now,
        }),
        u64::MAX,
    );
    let live = FakeLive::default();
    let mut t = turn(&f, Some((&svc, "web-probe")), Some(&live), None);
    t.web_search = korestra_api::llm::web_search_allowed(false);
    let input = korestra_api::chat::ChatInput {
        message: "What is the refund schedule?".into(),
        history: vec![],
        include_sources: true,
        include_pending: false,
    };
    korestra_api::chat::chat_turn(t, &input).await.unwrap();
    assert_eq!(seen.lock().unwrap().clone(), vec![true], "chat may search");
    assert!(
        !korestra_api::llm::web_search_allowed(true),
        "shared mode: off unless the owner turns it on"
    );
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
