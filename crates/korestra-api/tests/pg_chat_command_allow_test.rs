// SPDX-License-Identifier: Apache-2.0
//! A chat's commands under the project's allow-list,
//! on a real ledger:
//!
//! - Project settings can set `KORESTRA_CHAT_COMMAND_ALLOW` (prefixes); empty is
//!   the old behavior (any command, once the person allows it);
//! - a command outside the list never starts and is never asked about;
//! - the card says what the allow-list check found before the click;
//! - secrets are still put in only when it runs.

use std::time::Duration;

use serde_json::json;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

fn commands(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "run_command", "args": {"command": "echo greet $GREETING"}},
            {"tool": "run_command", "args": {"command": "rm -rf /tmp/korestra-never-ALLOW-MARKER"}},
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

#[tokio::test]
async fn a_command_outside_the_projects_allow_list_never_starts() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    korestra_api::connections::register_data_dir(&f.dir);
    let pool = f.pg.pool.clone();
    let pid = *f.project.as_uuid();
    let (status, body) = call(
        &f.state,
        "PUT",
        "/api/v1/variables",
        Some(json!({"variables": [{"name": "GREETING", "secret": true, "value": "hi-SECRET-77"}]})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{body}");
    let (status, body) = call(
        &f.state,
        "PUT",
        &format!("/api/v1/projects/{pid}/settings"),
        Some(json!({"settings": {"KORESTRA_CHAT_COMMAND_ALLOW": "echo greet\ngit status"}})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{body}");

    let session = korestra_api::chat::create_session(&pool, f.ctx, f.project, "allow")
        .await
        .unwrap();
    let (m, prompts) = model(commands);
    let handle = korestra_api::settings::in_local_project(
        &pool,
        *f.ctx.tenant_id.as_uuid(),
        pid,
        korestra_api::chat::start_turn(
            korestra_api::OwnedRunCtx {
                pool: pool.clone(),
                evidence: f.state.evidence.clone(),
                model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
                live: None,
                context: f.ctx,
                project: f.project,
                scope: None,
            },
            session.id,
            "Greet".into(),
            korestra_api::chat::TurnOptions {
                include_sources: true,
                include_pending: false,
            },
        ),
    )
    .await
    .unwrap();
    let mut asked = None;
    for _ in 0..200 {
        let feed = korestra_api::turn_feed::get(session.id).expect("the turn's feed");
        if let Some(a) = feed.state().approval {
            asked = Some(a);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let a = asked.expect("the allowed command is asked about");
    assert!(a.command.starts_with("echo greet"), "{a:?}");
    assert!(
        a.check.contains("allow-list") && a.check.contains("echo greet"),
        "the card says what the check found: {a:?}"
    );
    let (status, _) = call(
        &f.state,
        "POST",
        &format!(
            "/api/v1/projects/{pid}/chats/{}/approvals/{}",
            session.id, a.id
        ),
        Some(json!({"run": true})),
    )
    .await;
    assert_eq!(status.as_u16(), 200);
    handle.await.unwrap();

    let all = prompts.lock().unwrap().join("\n");
    assert!(
        all.contains("greet [secret GREETING]"),
        "secret put in only when run"
    );
    assert!(!all.contains("hi-SECRET-77"));
    assert!(
        all.contains("not on this project's chat allow-list"),
        "{all}"
    );
    let view = korestra_api::chat::load_session(&pool, f.ctx, f.project, None, session.id)
        .await
        .unwrap()
        .unwrap();
    let steps = view.messages.last().unwrap().reply.clone().unwrap()["steps"].clone();
    assert!(
        steps[1]["command"]["status"]
            .as_str()
            .unwrap_or("")
            .contains("not run"),
        "{steps}"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
