// SPDX-License-Identifier: Apache-2.0
//! Images in what is read go to a model that reads images, and a reply shows
//! images.
//! Images in Slack messages, Jira, Confluence, GitHub and the rest are sent to
//! the model with what it reads, and a chat's reply can show images.
//!
//! - a Slack message's images (one message is only an image), a Jira issue's
//!   and a Confluence page's image attachments are fetched and attached to the
//!   tool results, each with an id;
//! - the reply shows a source image and an SVG the chat drew, by id; the
//!   source image is saved with the reply and downloads as an image;
//! - a model that reads no images is told, and nothing is fetched;
//! - the project agent's reads carry their images too.

use std::sync::Arc;

use serde_json::{json, Value};

use korestra_api::chat_attachments::{MediaSetup, Takes};
use korestra_api::project_agent::{run_project_agent, RunOptions};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><rect width=\"40\" height=\"20\" fill=\"teal\"/></svg>";

fn image_id(prompt: &str, name: &str) -> Option<String> {
    tool_results(prompt).into_iter().find_map(|r| {
        r["result"]["images"]["given"]
            .as_array()?
            .iter()
            .find(|i| i["name"] == name)
            .and_then(|i| i["id"].as_str().map(String::from))
    })
}

fn reads_and_shows(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "CIMG"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}},
            {"tool": "confluence_read_page", "args": {"id": "123"}}
        ])),
        1 => tools(json!([
            {"tool": "create_file", "args": {"name": "flow.svg", "content": SVG}}
        ])),
        _ => {
            let flow = image_id(prompt, "flow.png").unwrap_or_else(|| {
                panic!(
                    "the flow image was given: {}",
                    tool_results(prompt)[0]["result"]
                )
            });
            let drawn = tool_results(prompt)
                .into_iter()
                .find_map(|r| r["result"]["image_id"].as_str().map(String::from))
                .expect("the SVG is an image");
            let message = id_with(prompt, "IMG-MARKER").expect("the message was read");
            answer(json!([
                {"text": "The refund flow was redrawn.", "citation_ids": [message]},
                {"text": format!("![The refund flow]({flow})"), "citation_ids": []},
                {"text": format!("![Summary]({drawn})"), "citation_ids": []},
                {"text": "![made up](Lzzzzzzzzq)", "citation_ids": []}
            ]))
        }
    }
}

async fn run_turn(f: &Fixture, live: Arc<FakeLive>, takes: Takes) -> (Value, Vec<String>) {
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"channels": ["C1", "CIMG"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let session = korestra_api::chat::create_session(&f.pg.pool, f.ctx, f.project, "flow")
        .await
        .unwrap();
    let (m, prompts) = model(reads_and_shows);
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
        "What does the new refund flow look like?".into(),
        korestra_api::chat::TurnOptions {
            include_sources: true,
            include_pending: false,
        },
        vec![],
        Some(MediaSetup::new(takes)),
    )
    .await
    .unwrap();
    handle.await.unwrap();
    let view = korestra_api::chat::load_session(&f.pg.pool, f.ctx, f.project, None, session.id)
        .await
        .unwrap()
        .unwrap();
    let mut reply = view.messages.last().unwrap().reply.clone().unwrap();
    reply["session"] = json!(session.id);
    let sent = prompts.lock().unwrap().clone();
    (reply, sent)
}

#[tokio::test]
async fn images_read_go_to_the_model_and_the_reply_shows_them() {
    std::env::set_var("KORESTRA_SOURCE_IMAGES", "on");
    let f = fixture().await;
    let live = Arc::new(FakeLive::default());
    let (reply, sent) = run_turn(
        &f,
        live.clone(),
        Takes {
            image: true,
            ..Takes::none()
        },
    )
    .await;

    // Given with the reads: the message's, the image-only message's, the
    // issue's and the page's.
    for name in [
        "flow.png",
        "whiteboard.png",
        "pay7-screen.png",
        "auth-diagram.png",
    ] {
        assert!(
            sent[1].contains(&format!("[attached image: {name} (image/png)]")),
            "{name} went to the model: {}",
            &sent[1][sent[1].len().saturating_sub(3000)..]
        );
    }
    let read = tool_results(&sent[1]);
    assert!(
        read[0]["result"]
            .to_string()
            .contains("[image: whiteboard.png]"),
        "a message that is only an image is an item: {}",
        read[0]["result"]
    );
    let calls = live.called();
    assert!(
        calls.iter().any(
            |c| c.starts_with("fetch_image slack https://files.slack.com/") && c.ends_with("false")
        ),
        "fetched with the token that read it (the bot): {calls:?}"
    );

    // The reply shows the source image and the SVG; the made-up one is gone.
    let sections: Vec<&str> = reply["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["text"].as_str().unwrap())
        .collect();
    assert_eq!(sections.len(), 3, "{reply}");
    assert!(
        sections[1].starts_with("![The refund flow](L"),
        "{sections:?}"
    );
    let images = reply["images"].as_array().expect("images listed");
    assert_eq!(images.len(), 2, "{reply}");
    assert_eq!(images[0]["media_type"], "image/png");
    assert_eq!(images[1]["media_type"], "image/svg+xml");
    assert_eq!(
        images[1]["file"], reply["files"][0]["id"],
        "the SVG is the file the chat wrote"
    );
    let file = images[0]["file"].as_str().expect("saved with the reply");
    let (status, headers, body) = download(
        &f.state,
        &format!(
            "/api/v1/projects/{}/chats/{}/files/{file}",
            f.project.as_uuid(),
            reply["session"].as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(status.as_u16(), 200);
    assert!(body == png_bytes(), "the image itself");
    let header = |k: &str| {
        headers
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    assert_eq!(header("content-type"), "image/png");
    assert!(header("content-security-policy").contains("sandbox"));

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn reads_only(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "slack_read_channel", "args": {"channel": "CIMG"}},
            {"tool": "jira_read_issue", "args": {"key": "PAY-7"}}
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

#[tokio::test]
async fn a_model_that_reads_no_images_is_told_and_nothing_is_fetched() {
    let f = fixture().await;
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"channels": ["CIMG"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let live = FakeLive::default();
    let (svc, prompts) = model(reads_only);
    korestra_api::chat::chat_turn(
        turn(&f, Some((&svc, "fake")), Some(&live), None),
        &korestra_api::chat::ChatInput {
            message: "Show me the flow".into(),
            history: vec![],
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert!(!sent[1].contains("[attached image"), "nothing attached");
    let read = tool_results(&sent[1]);
    assert_eq!(read[0]["result"]["images"]["not_shown"], 2, "{}", read[0]);
    let calls = live.called();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("fetch_image") || c.starts_with("images_of")),
        "no image is fetched or listed for a model that cannot see it: {calls:?}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn agent_reads_images(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "slack_read_channel", "args": {"channel": "CIMG"}}]));
    }
    tools(json!([{"tool": "finish", "args": {"summary": "looked"}}]))
}

#[tokio::test]
async fn the_project_agent_reads_images_with_what_it_reads() {
    std::env::set_var("KORESTRA_SOURCE_IMAGES", "on");
    let f = fixture().await;
    sqlx::query("UPDATE sources SET config = $1 WHERE id = $2")
        .bind(json!({"channels": ["CIMG"]}))
        .bind(f.slack_source)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    let live = FakeLive::default();
    let (svc, prompts) = model(agent_reads_images);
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
            max_steps: 3,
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
        sent[1].contains("[attached image: flow.png (image/png)]"),
        "the agent's model sees the image"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
