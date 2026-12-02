// SPDX-License-Identifier: Apache-2.0
//! Relative times stay in the source's words,
//! through the real project agent loop with a scripted model:
//!
//! - a statement that turns "by the end of the month" into a calendar date
//!   is refused with the reason; one that keeps the words is published, its
//!   worked-out date kept beside it as inferred;
//! - the same words read two months later, worked out to another date, do
//!   not silently change what is published: they are asked about.

use serde_json::{json, Value};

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

fn options() -> RunOptions {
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
    }
}

fn september(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([{"tool": "slack_read_channel", "args": {"channel": "CDATE"}}])),
        1 => {
            let id = id_with(prompt, "DATE-MARKER").unwrap_or_default();
            tools(json!([
                {"tool": "propose_memory", "args": {
                    "statement": "The kiln upgrade ships on 30 September 2026.",
                    "subject": "kiln upgrade", "predicate": "ships", "value": "2026-09-30",
                    "evidence": [{"id": id, "quote": "we ship the kiln upgrade by the end of the month"}]}},
                {"tool": "propose_memory", "args": {
                    "statement": "The kiln upgrade ships by the end of the month.",
                    "subject": "kiln upgrade", "predicate": "ships",
                    "when": "by the end of the month", "date": "2026-09-30",
                    "evidence": [{"id": id, "quote": "we ship the kiln upgrade by the end of the month"}]}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "proposed the ship date"}}])),
    }
}

fn november(prompt: &str) -> String {
    match step_of(prompt) {
        0 => tools(json!([{"tool": "slack_read_channel", "args": {"channel": "CDATE"}}])),
        1 => {
            let id = id_with(prompt, "DATE-MARKER").unwrap_or_default();
            tools(json!([
                {"tool": "propose_memory", "args": {
                    "statement": "The kiln upgrade ships by the end of the month.",
                    "subject": "kiln upgrade", "predicate": "ships",
                    "when": "by the end of the month", "date": "2026-11-30",
                    "evidence": [{"id": id, "quote": "update: we ship the kiln upgrade by the end of the month"}]}}
            ]))
        }
        _ => tools(json!([{"tool": "finish", "args": {"summary": "read it again"}}])),
    }
}

async fn candidates(f: &Fixture, status: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT payload->'candidate' FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND status = $3
            AND payload->'candidate'->>'subject' = 'kiln upgrade'",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(status)
    .fetch_all(&f.pg.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn relative_times_keep_their_words_and_a_later_reading_does_not_flip_the_date() {
    let f = fixture().await;
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"channels": ["C1", "CDATE"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let live = FakeLive::default();
    let run = |respond: fn(&str) -> String| {
        let (svc, prompts) = model(respond);
        (svc, prompts)
    };

    let (svc, prompts) = run(september);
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
    assert_eq!(
        report.proposals, 1,
        "only the statement in the source's words: {report:?}"
    );
    let said = prompts.lock().unwrap().join("\n");
    assert!(
        said.contains("keep the source's words"),
        "the refusal reached the model"
    );
    let published = candidates(&f, "approved").await;
    assert_eq!(published.len(), 1, "{published:?}");
    let c = &published[0];
    assert_eq!(
        c["statement"],
        "The kiln upgrade ships by the end of the month."
    );
    assert_eq!(c["time_words"], "by the end of the month");
    assert_eq!(c["resolved_date"], "2026-09-30");
    assert_eq!(c["date_basis"], "inferred");

    // Two months later the same words resolve to another date.
    let (svc, _) = run(november);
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
    assert_eq!(report.conflicts, 1, "asked about, not ignored: {report:?}");
    let published = candidates(&f, "approved").await;
    assert_eq!(published.len(), 1);
    assert_eq!(
        published[0]["resolved_date"], "2026-09-30",
        "the published date did not flip"
    );
    let open = candidates(&f, "open").await;
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0]["resolved_date"], "2026-11-30");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
