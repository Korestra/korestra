// SPDX-License-Identifier: Apache-2.0
//! The project agent's run says how full its context is — now while it
//! runs, and its peak — so a person sees how near it is to compacting.

use serde_json::json;

use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn read_then_finish(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        tools(json!([{"tool": "search_memory", "args": {"query": "tokens"}}]))
    } else {
        tools(json!([{"tool": "finish", "args": {"summary": "done"}}]))
    }
}

#[tokio::test]
async fn an_agent_run_says_how_full_its_context_is() {
    let f = fixture().await;
    let (svc, _prompts) = model(read_then_finish);
    let svc = svc.with_context_window(60_000);
    let report = run_project_agent(
        korestra_api::RunCtx {
            pool: &f.pg.pool,
            evidence: &f.state.evidence,
            model: &svc,
            model_name: "fake",
            live: Some(&FakeLive::default()),
            context: f.ctx,
            project: *f.project.as_uuid(),
        },
        RunOptions {
            trigger: "schedule",
            instruction: None,
            max_steps: 5,
            auto_publish: true,
            shared: false,
            notifier: None,
            compact_at: 75,
            fresh_start: false,
            web: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");

    let (status, runs) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{}/agent/runs", f.project),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{runs}");
    let run = &runs["runs"][0];
    let context = &run["context"];
    assert!(context["percent"].as_u64().unwrap() > 0, "{run}");
    assert!(context["window_tokens"].as_u64().unwrap() > 0, "{run}");
    assert_eq!(context["compact_at"], 75, "{run}");
    assert!(
        run["context_peak"].as_u64().unwrap() >= context["percent"].as_u64().unwrap(),
        "{run}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
