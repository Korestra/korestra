// SPDX-License-Identifier: Apache-2.0
//! A command's step opens to the whole command and its output: when an
//! agent or a chat runs a command, its step in the tool calls list expands to
//! the full command and what it printed.
//!
//! A custom agent's run (a chat bound to the agent; its commands run without
//! asking in local mode) runs a long command printing to both streams: the
//! stored step keeps the command whole and everything the run kept of its
//! output, the secret shown only by name.

use std::time::Duration;

use serde_json::json;

use korestra_api::custom_agents;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const SECRET: &str = "step-SECRET-9191";

/// Longer than the 120 characters a step's one-line detail shows.
fn long_command() -> String {
    format!(
        "for i in $(seq 1 40); do echo \"LINE-$i of the deployment check\"; done; \
         echo \"token=$DEPLOY_TOKEN\"; echo STDERR-MARKER >&2; echo '{}'; exit 3",
        "x".repeat(60)
    )
}

fn runs_it(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "run_command", "args": {"command": long_command()}}]));
    }
    let ran = id_with(prompt, "LINE-1 ");
    answer(json!([{"text": "The check failed with exit code 3.",
                   "citation_ids": ran.into_iter().collect::<Vec<_>>()}]))
}

#[tokio::test]
async fn a_command_step_keeps_the_whole_command_and_its_output() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    korestra_api::connections::register_data_dir(&f.dir);
    let pool = f.pg.pool.clone();
    let pid = *f.project.as_uuid();

    let (status, agent) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{pid}/agents"),
        Some(json!({
            "name": "Checker",
            "instructions": "Run the deployment check.",
            // It runs commands: a new agent runs none unless told to.
            "commands": true,
            "allowed_commands": ["*"],
            "variables": [{"name": "DEPLOY_TOKEN", "secret": true, "value": SECRET}],
        })),
    )
    .await;
    assert_eq!(status.as_u16(), 201, "{agent}");
    let row = custom_agents::load(
        &pool,
        *f.ctx.tenant_id.as_uuid(),
        pid,
        agent["id"].as_str().unwrap().parse().unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    let (m, _) = model(runs_it);
    let (session, handle) = custom_agents::start(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: Some((m, "fake".into(), None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        korestra_api::custom_agents::AgentStart {
            row: &row,
            trigger: "manual",
            schedule: None,
            message: "Check the deployment".into(),
            attachments: vec![],
            picked: None,
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("the run ends")
        .unwrap();

    let view = korestra_api::chat::load_session(&pool, f.ctx, f.project, None, session.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages.last().unwrap().reply.clone().unwrap();
    let step = &reply["steps"][0];
    assert_eq!(step["tool"], "run_command", "{reply}");
    let shown = &step["command"];
    assert_eq!(
        shown["command"],
        json!(long_command()),
        "the command whole, not its first 120 characters: {step}"
    );
    assert_eq!(shown["place"], "this machine", "{step}");
    assert_eq!(shown["status"], "exit code 3", "{step}");
    let output = shown["output"].as_str().unwrap_or_default();
    for want in [
        "LINE-1 of",
        "LINE-40 of",
        "token=[secret DEPLOY_TOKEN]",
        "STDERR-MARKER",
    ] {
        assert!(
            output.contains(want),
            "{want} in the step's output: {output:?}"
        );
    }
    assert!(
        !reply.to_string().contains(SECRET),
        "the secret is never in the reply"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
