// SPDX-License-Identifier: Apache-2.0
//! The agent log: every run writes what it does to
//! `<data-dir>/logs/agent.log` — start, each model call, each tool, the
//! finishing work, and a last "run over" line — so a run that seems stuck
//! says where, and one that ended says so.

use serde_json::json;

use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn finish_at_once(_: &str) -> String {
    tools(json!([
        {"tool": "save_notes", "args": {"text": "covered nothing"}},
        {"tool": "finish", "args": {"summary": "nothing to do"}}
    ]))
}

#[tokio::test]
async fn a_run_writes_its_steps_and_its_end_to_the_agent_log() {
    let dir = std::env::temp_dir().join(format!("korestra-agent-log-{}", uuid::Uuid::new_v4()));
    let path = korestra_api::logfile::init_agent_log(&dir).unwrap();
    let f = fixture().await;
    let (svc, _) = model(finish_at_once);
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
    assert_eq!(report.status, "done", "{report:?}");

    let log = std::fs::read_to_string(&path).unwrap();
    let short = &report.id.to_string()[..8];
    for expected in [
        "run started",
        "call 1/4: asking fake",
        "call 1: answered after",
        "step 1 tool save_notes",
        "step 2 tool finish",
        "loop ended (done)",
        "run over: done",
    ] {
        assert!(log.contains(expected), "{expected} missing in:\n{log}");
    }
    assert!(
        log.contains(&format!("[{short}]")),
        "lines name the run:\n{log}"
    );
    std::fs::remove_dir_all(&dir).ok();
    f.pg.pool.close().await;
}
