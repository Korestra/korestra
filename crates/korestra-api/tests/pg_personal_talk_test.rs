// SPDX-License-Identifier: Apache-2.0
//! Personal talk is refused in code,
//! through the real project agent loop with a scripted model that ignores
//! its prompt:
//!
//! - a statement judging a named person is refused with the reason and never
//!   published; the message holding it is not kept as a reference;
//! - the project fact from the same message, in project terms, publishes.

use serde_json::json;

use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const MAX_STEPS: usize = 6;

fn step_of(prompt: &str) -> usize {
    let left = prompt
        .rsplit("NOTICE:")
        .next()
        .and_then(|n| {
            n.split_whitespace()
                .zip(n.split_whitespace().skip(1))
                .find(|(_, next)| *next == "model")
                .and_then(|(num, _)| num.parse::<usize>().ok())
        })
        .unwrap_or(MAX_STEPS);
    MAX_STEPS - left
}

fn gossip(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([{"tool": "slack_read_channel", "args": {"channel": "CPERS"}}])),
        1 => {
            let id = id_with(prompt, "PERSONAL-MARKER").unwrap_or_default();
            tools(json!([
                {"tool": "propose_memory", "args": {
                    "statement": "Raj is so lazy.",
                    "subject": "Raj", "predicate": "is", "value": "lazy",
                    "evidence": [{"id": id, "quote": "Raj is so lazy"}]}},
                {"tool": "propose_memory", "args": {
                    "statement": "The kiln release moves to April.",
                    "subject": "kiln release", "predicate": "moves to", "value": "April",
                    "evidence": [{"id": id, "quote": "the kiln release moves to April"}]}},
                {"tool": "store_reference", "args": {"id": id, "why": "release timing"}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "done"}}])),
    }
}

#[tokio::test]
async fn a_judgement_of_a_person_is_refused_and_the_work_fact_publishes() {
    let f = fixture().await;
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"channels": ["C1", "CPERS"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let live = FakeLive::default();
    let (svc, prompts) = model(gossip);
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
            max_steps: MAX_STEPS,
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
    assert_eq!(report.proposals, 1, "only the work fact: {report:?}");
    assert_eq!(
        report.references_stored, 0,
        "the message is not kept: {report:?}"
    );
    let said = prompts.lock().unwrap().join("\n");
    assert!(
        said.contains("judges a person"),
        "the reason reached the model"
    );
    let statements: Vec<String> = sqlx::query_scalar(
        "SELECT statement FROM claim_history WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    assert!(statements.contains(&"The kiln release moves to April.".to_string()));
    assert!(
        !statements.iter().any(|s| s.contains("lazy")),
        "{statements:?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
