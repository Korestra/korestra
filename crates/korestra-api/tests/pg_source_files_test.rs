// SPDX-License-Identifier: Apache-2.0
//! Files attached in sources.
//! The model reads the files and images attached in Slack messages, GitHub pull
//! requests, Jira issues, Confluence pages and Google Chat.
//!
//! - a Slack message's files (one message is only a file), a Jira issue's and
//!   a Confluence page's attachments are listed with ids;
//! - `read_source_file` downloads one with the credential that read its item
//!   and shows its text, or the parts about a query; the reply cites it;
//! - a file whose text looks like a credential is withheld;
//! - `KORESTRA_SOURCE_FILES=off` lists none and offers no tool;
//! - the project agent reads a file and keeps it in the references.

use std::sync::Arc;

use serde_json::{json, Value};

use korestra_api::chat_attachments::{MediaSetup, Takes};
use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/stored_settings.rs"]
mod stored;
use chat_fixture::*;

/// `KORESTRA_SOURCE_FILES` is the process's: a test that turns it off must not
/// overlap one that reads files.
static SWITCHES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Every file the reads listed: name → id.
fn listed(prompt: &str) -> Vec<(String, String)> {
    fn walk(v: &Value, out: &mut Vec<(String, String)>) {
        match v {
            Value::Object(m) => {
                if let Some(files) = m.get("files").and_then(|f| f.as_array()) {
                    for f in files {
                        if let (Some(n), Some(i)) = (f["name"].as_str(), f["id"].as_str()) {
                            out.push((n.to_string(), i.to_string()));
                        }
                    }
                }
                m.values().for_each(|x| walk(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for r in tool_results(prompt) {
        walk(&r["result"], &mut out);
    }
    out
}

fn file_id(prompt: &str, name: &str) -> String {
    listed(prompt)
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, i)| i)
        .unwrap_or_else(|| panic!("{name} was listed: {:?}", listed(prompt)))
}

fn reads_files(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "CFILE"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}},
            {"tool": "confluence_read_page", "args": {"id": "123"}}
        ])),
        1 => tools(json!([
            {"tool": "read_source_file", "args": {"id": file_id(prompt, "runbook.txt")}},
            {"tool": "read_source_file", "args": {"id": file_id(prompt, "pay7-notes.txt"), "query": "settle"}},
            {"tool": "read_source_file", "args": {"id": file_id(prompt, "leaked.txt")}}
        ])),
        _ => answer(json!([
            {"text": "Restart the kiln service.", "citation_ids": [file_id(prompt, "runbook.txt")]},
            {"text": "Refunds settle in 3 working days.", "citation_ids": [file_id(prompt, "pay7-notes.txt")]}
        ])),
    }
}

fn reads_only(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "CFILE"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}}
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

async fn run_turn(
    f: &Fixture,
    live: Arc<FakeLive>,
    script: fn(&str) -> String,
) -> (Value, Vec<String>) {
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"channels": ["C1", "CFILE"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let session = korestra_api::chat::create_session(&f.pg.pool, f.ctx, f.project, "files")
        .await
        .unwrap();
    let (m, prompts) = model(script);
    // As a request about the project runs: with what it set for itself.
    let (tenant, project) = (*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    korestra_api::settings::in_local_project(&f.pg.pool, tenant, project, async {
        let handle = korestra_api::chat::start_turn_files(
            korestra_api::OwnedRunCtx {
                pool: f.pg.pool.clone(),
                evidence: f.state.evidence.clone(),
                model: Some((m, "fake".into(), None)),
                live: Some(live),
                context: f.ctx,
                project: f.project,
                scope: None,
            },
            session.id,
            "How is the kiln restarted, and when do refunds settle?".into(),
            korestra_api::chat::TurnOptions {
                include_sources: true,
                include_pending: false,
            },
            vec![],
            Some(MediaSetup::new(Takes::none())),
        )
        .await
        .unwrap();
        handle.await.unwrap();
    })
    .await;
    let view = korestra_api::chat::load_session(&f.pg.pool, f.ctx, f.project, None, session.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages.last().unwrap().reply.clone().unwrap();
    let sent = prompts.lock().unwrap().clone();
    (reply, sent)
}

#[tokio::test]
async fn files_in_sources_are_listed_read_and_cited_and_a_switch_stops_them() {
    let _switches = SWITCHES.lock().await;
    std::env::remove_var("KORESTRA_SOURCE_FILES");
    let f = fixture().await;
    let live = Arc::new(FakeLive::default());
    let (reply, sent) = run_turn(&f, live.clone(), reads_files).await;

    assert!(
        sent[0].contains("- read_source_file {"),
        "the tool is offered"
    );
    let names: Vec<String> = listed(&sent[1]).into_iter().map(|(n, _)| n).collect();
    for name in [
        "runbook.txt",
        "leaked.txt",
        "pay7-notes.txt",
        "auth-notes.csv",
    ] {
        assert!(names.iter().any(|n| n == name), "{name} listed: {names:?}");
    }
    assert!(
        tool_results(&sent[1])[0]["result"]
            .to_string()
            .contains("[file: leaked.txt]"),
        "a message that is only a file is an item"
    );

    let read: Vec<Value> = tool_results(&sent[2])
        .into_iter()
        .filter(|r| r["tool"] == "read_source_file")
        .collect();
    assert_eq!(read.len(), 3, "{read:?}");
    let runbook = &read[0]["result"];
    assert!(
        runbook["text"].as_str().unwrap().contains("RUNBOOK-MARKER"),
        "{runbook}"
    );
    assert_eq!(runbook["name"], "runbook.txt");
    let notes = &read[1]["result"];
    assert_eq!(notes["matches"], 1, "{notes}");
    assert!(notes["parts"][0]["text"]
        .as_str()
        .unwrap()
        .contains("PAY7-NOTES-MARKER"));
    let leaked = read[2]["result"]["text"].as_str().unwrap_or_default();
    assert!(
        leaked.contains("DB host is db1") && leaked.contains("[line withheld"),
        "a credential line in a file is withheld: {}",
        read[2]["result"]
    );
    assert!(
        !sent[2].contains("hunter2-in-source-file"),
        "the secret never reached the model"
    );
    let calls = live.called();
    assert!(
        calls
            .iter()
            .any(|c| c
                == "fetch_file slack https://files.slack.com/files-pri/T1-F2/runbook.txt false"),
        "fetched with the token that read it (the bot): {calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "files_of jira PAY-7"),
        "{calls:?}"
    );

    let cited: Vec<String> = reply["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["citations"].as_array().cloned().unwrap_or_default())
        .map(|c| c["label"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(cited.iter().any(|l| l == "file · runbook.txt"), "{reply}");
    assert!(
        cited.iter().any(|l| l == "file · pay7-notes.txt"),
        "{reply}"
    );

    // Off: nothing listed, no tool.
    let (pool, tenant, project) = (
        f.pg.pool.clone(),
        *f.ctx.tenant_id.as_uuid(),
        *f.project.as_uuid(),
    );
    stored::save_for_project(
        &pool,
        tenant,
        project,
        &[("KORESTRA_SOURCE_FILES", Some("off"))],
    )
    .await;
    let live = Arc::new(FakeLive::default());
    let (_, sent) = run_turn(&f, live.clone(), reads_only).await;
    stored::save_for_project(&pool, tenant, project, &[("KORESTRA_SOURCE_FILES", None)]).await;
    assert!(!sent[0].contains("read_source_file"), "not offered");
    assert!(listed(&sent[1]).is_empty(), "{:?}", listed(&sent[1]));
    assert!(!live.called().iter().any(|c| c.starts_with("files_of")));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn agent_keeps_a_file(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "jira_read_issue", "args": {"key": "PAY-7"}}])),
        1 => tools(json!([
            {"tool": "read_source_file", "args": {"id": file_id(prompt, "pay7-notes.txt")}}
        ])),
        2 => tools(json!([
            {"tool": "store_reference", "args": {"id": file_id(prompt, "pay7-notes.txt"), "why": "refund timing"}}
        ])),
        _ => tools(json!([{"tool": "finish", "args": {"summary": "kept the notes"}}])),
    }
}

#[tokio::test]
async fn the_project_agent_reads_a_file_and_keeps_it() {
    let _switches = SWITCHES.lock().await;
    std::env::remove_var("KORESTRA_SOURCE_FILES");
    let f = fixture().await;
    let live = FakeLive::default();
    let (svc, prompts) = model(agent_keeps_a_file);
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
            max_steps: 5,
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
    let sent = prompts.lock().unwrap().clone();
    let stored: Vec<Value> = tool_results(&sent[3])
        .into_iter()
        .filter(|r| r["tool"] == "store_reference")
        .collect();
    assert!(
        stored[0]["result"]["stored"].is_string(),
        "kept: {}",
        stored[0]["result"]
    );
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM reference_entries WHERE tenant_id = $1 AND body ILIKE '%PAY7-NOTES-MARKER%'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .fetch_one(&f.pg.pool)
    .await
    .unwrap();
    assert!(kept >= 1, "the file's text is in the references");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// The model reads files, images and videos in every mode. A video (or a recording, or a scan) attached in a source goes
/// to a model that takes it in every kind of turn — a chat with no file of
/// its own attached, and the scheduled project agent — not only in a chat
/// where the person also attached a file.
fn watches_the_demo(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([{"tool": "jira_read_issue", "args": {"key": "PAY-7"}}])),
        1 => tools(json!([
            {"tool": "read_source_file", "args": {"id": file_id(prompt, "demo.mp4")}}
        ])),
        _ => answer(json!([{"text": "The demo shows a refund.",
                            "citation_ids": [file_id(prompt, "demo.mp4")]}])),
    }
}

fn agent_watches_the_demo(prompt: &str) -> String {
    if steps_so_far(prompt) < 2 {
        return watches_the_demo(prompt);
    }
    tools(json!([{"tool": "finish", "args": {"summary": "watched the demo"}}]))
}

#[tokio::test]
async fn a_video_in_a_source_reaches_any_model_that_takes_it_in_every_kind_of_turn() {
    let _switches = SWITCHES.lock().await;
    std::env::remove_var("KORESTRA_SOURCE_FILES");
    let f = fixture().await;

    // A chat whose model watches video, with no file of its own attached.
    let session = korestra_api::chat::create_session(&f.pg.pool, f.ctx, f.project, "demo")
        .await
        .unwrap();
    let (m, prompts) = model(watches_the_demo);
    let handle = korestra_api::chat::start_turn_files(
        korestra_api::OwnedRunCtx {
            pool: f.pg.pool.clone(),
            evidence: f.state.evidence.clone(),
            model: Some((m, "fake".into(), None)),
            live: Some(Arc::new(FakeLive::default())),
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        session.id,
        "What does the PAY-7 demo show?".into(),
        korestra_api::chat::TurnOptions {
            include_sources: true,
            include_pending: false,
        },
        vec![],
        Some(MediaSetup::new(Takes::all())),
    )
    .await
    .unwrap();
    handle.await.unwrap();
    let sent = prompts.lock().unwrap().clone();
    let read = tool_results(&sent[2])
        .into_iter()
        .find(|r| r["tool"] == "read_source_file")
        .unwrap();
    assert!(
        sent[2].contains("[attached video: demo.mp4 (video/mp4)]"),
        "the video went to the model: {}",
        read["result"]
    );

    // The scheduled project agent, whose model (by the price list) watches video.
    let prices = f.dir.join("prices.json");
    std::fs::write(
        &prices,
        json!({"korestra-test-watcher": {
            "mode": "chat", "litellm_provider": "openai",
            "input_cost_per_token": 1e-7, "output_cost_per_token": 2e-7,
            "supports_vision": true, "supports_video_input": true,
            "supports_audio_input": true, "supports_pdf_input": true
        }})
        .to_string(),
    )
    .unwrap();
    korestra_api::price_book::store()
        .load_saved(&prices)
        .unwrap();
    let live = FakeLive::default();
    let (svc, prompts) = model(agent_watches_the_demo);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "korestra-test-watcher",
            live: Some(&live),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        RunOptions {
            trigger: "schedule",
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
    let sent = prompts.lock().unwrap().clone();
    assert!(
        sent[2].contains("[attached video: demo.mp4 (video/mp4)]"),
        "the scheduled agent watched it too: {:?}",
        tool_results(&sent[2])
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
