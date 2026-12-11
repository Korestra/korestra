// SPDX-License-Identifier: Apache-2.0
//! Images that may hold secrets,
//! on a real ledger with a stand-in for the providers:
//!
//! - an image given to a model is recorded as NOT screened, on the tool step
//!   and in what the model is told — Korestra never claims it was scrubbed;
//! - an image from an excluded place (a page the project excludes, an
//!   address under an excluded web address) is refused, never fetched;
//! - `KORESTRA_SOURCE_IMAGES=off` gives no image at all.

use std::sync::Arc;

use serde_json::{json, Value};

use korestra_api::chat_attachments::{MediaSetup, Takes};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/stored_settings.rs"]
mod stored;
use chat_fixture::*;

fn reads(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "CIMG"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}},
            {"tool": "confluence_read_page", "args": {"id": "82"}}
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

async fn turn_reply(f: &Fixture, live: Arc<FakeLive>) -> (Value, Vec<String>) {
    let session = korestra_api::chat::create_session(&f.pg.pool, f.ctx, f.project, "images")
        .await
        .unwrap();
    let (m, prompts) = model(reads);
    // As a request about the project runs: with what it set for itself.
    let (tenant, project) = (*f.ctx.tenant_id.as_uuid(), *f.project.as_uuid());
    korestra_api::settings::in_local_project(&f.pg.pool, tenant, project, async {
        korestra_api::chat::start_turn_files(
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
            "Show me the screens".into(),
            korestra_api::chat::TurnOptions {
                include_sources: true,
                include_pending: false,
            },
            vec![],
            Some(MediaSetup::new(Takes {
                image: true,
                ..Takes::none()
            })),
        )
        .await
        .unwrap()
        .await
        .unwrap();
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
async fn images_are_marked_unscreened_and_excluded_ones_are_never_fetched() {
    let f = fixture().await;
    let images = |on: &'static str| {
        let (pool, tenant, project) = (
            f.pg.pool.clone(),
            *f.ctx.tenant_id.as_uuid(),
            *f.project.as_uuid(),
        );
        async move {
            stored::save_for_project(
                &pool,
                tenant,
                project,
                &[("KORESTRA_SOURCE_IMAGES", Some(on))],
            )
            .await
        }
    };
    images("on").await;
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"channels": ["C1", "CIMG"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let (status, saved) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{}/excludes", f.project),
        Some(json!({"excludes": [
            "confluence:123",
            "https://acme.atlassian.net/attachments/PAY-7/"
        ]})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{saved}");

    let live = Arc::new(FakeLive::default());
    let (reply, sent) = turn_reply(&f, live.clone()).await;
    let results = tool_results(&sent[1]);
    let slack = &results[0]["result"]["images"];
    assert_eq!(slack["given"].as_array().unwrap().len(), 2, "{slack}");
    assert_eq!(slack["screened"], false, "{slack}");
    assert!(
        slack["note"].as_str().unwrap().contains("not screened"),
        "{slack}"
    );
    // Refused before any fetch: the issue's image under an excluded address,
    // the page's image attached to an excluded page.
    for r in &results[1..] {
        let not = r["result"]["images"]["not_given"].to_string();
        assert!(not.contains("excluded by this project"), "{r}");
    }
    let calls = live.called();
    assert!(
        !calls
            .iter()
            .any(|c| c.contains("PAY-7/pay7-screen") || c.contains("attachments/123/")),
        "never fetched: {calls:?}"
    );
    // The step says it, and so does the stored reply.
    let steps = reply["steps"].as_array().unwrap();
    let read = steps
        .iter()
        .find(|s| s["tool"] == "slack_read_channel")
        .unwrap();
    assert_eq!(read["images_unscreened"], 2, "{read}");
    assert!(
        read["outcome"].as_str().unwrap().contains("not screened"),
        "{read}"
    );
    assert!(
        !reply.to_string().contains("scrubbed"),
        "never claims a scrub"
    );

    // Off: nothing given, nothing fetched.
    images("off").await;
    let live = Arc::new(FakeLive::default());
    let (_, sent) = turn_reply(&f, live.clone()).await;
    assert!(
        !sent[1].contains("[attached image"),
        "no image with KORESTRA_SOURCE_IMAGES=off"
    );
    assert!(
        !live.called().iter().any(|c| c.starts_with("fetch_image")),
        "{:?}",
        live.called()
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
