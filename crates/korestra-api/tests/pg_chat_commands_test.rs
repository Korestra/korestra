// SPDX-License-Identifier: Apache-2.0
//! A chat runs commands, each allowed by the person, with the project's
//! variables.
//!
//! * project variables are set once (a secret never shown back);
//! * a chat's command waits for the person: allowed, it runs with the
//!   project's variables (the secret replaced by its name in what the model
//!   sees); refused, it does not run and the model is told;
//! * a custom agent gets the project's variables too, its own of the same name
//!   winning, and runs without asking.

use std::time::Duration;

use serde_json::json;

use korestra_api::custom_agents;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const SECRET: &str = "glob-SECRET-4242";

fn two_commands(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "run_command", "args": {"command": "echo greet=$GREETING key=$API_KEY"}},
            {"tool": "run_command", "args": {"command": "echo REFUSED-MARKER"}},
        ]));
    }
    let ran = id_with(prompt, "greet=");
    answer(json!([{"text": "It printed the greeting.",
                   "citation_ids": ran.into_iter().collect::<Vec<_>>()}]))
}

fn agent_command(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "run_command", "args": {"command": "echo greet=$GREETING key=$API_KEY"}},
        ]));
    }
    let ran = id_with(prompt, "greet=");
    answer(json!([{"text": "Done.", "citation_ids": ran.into_iter().collect::<Vec<_>>()}]))
}

#[tokio::test]
async fn a_chat_runs_only_the_commands_the_person_allows_with_the_projects_variables() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    korestra_api::connections::register_data_dir(&f.dir);
    let pool = f.pg.pool.clone();
    let pid = *f.project.as_uuid();

    // Set once, for every command of the install (local mode).
    let (status, saved) = call(
        &f.state,
        "PUT",
        "/api/v1/variables",
        Some(json!({"variables": [
            {"name": "GREETING", "secret": false, "value": "hello-global"},
            {"name": "API_KEY", "secret": true, "value": SECRET},
        ]})),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{saved}");
    assert!(!saved.to_string().contains(SECRET), "{saved}");
    assert_eq!(saved["variables"][0]["value"], "hello-global");
    assert_eq!(saved["variables"][1]["value"], custom_agents::HIDDEN);
    // Saved back as shown: the secret is kept.
    let (_, again) = call(
        &f.state,
        "PUT",
        "/api/v1/variables",
        Some(json!({"variables": saved["variables"].clone()})),
    )
    .await;
    assert_eq!(again["variables"][1]["set"], true);

    // A chat: the first command is allowed, the second refused.
    let session = korestra_api::chat::create_session(&pool, f.ctx, f.project, "check")
        .await
        .unwrap();
    let (m, prompts) = model(two_commands);
    let handle = korestra_api::chat::start_turn(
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
        "Print the greeting".into(),
        korestra_api::chat::TurnOptions {
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let base = format!("/api/v1/projects/{pid}/chats/{}", session.id);
    let mut answered = Vec::new();
    for run in [true, false] {
        let mut waiting = None;
        for _ in 0..200 {
            let feed = korestra_api::turn_feed::get(session.id).expect("the turn's feed");
            if let Some(a) = feed.state().approval.filter(|a| !answered.contains(&a.id)) {
                waiting = Some(a);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let a = waiting.expect("the turn asks before running a command");
        assert_eq!(a.place, "this machine");
        // The pending reply carries it too (written just after), for a page
        // that polls.
        let mut view = json!(null);
        for _ in 0..100 {
            view = call(&f.state, "GET", &base, None).await.1;
            if view["messages"][1]["reply"]["approval"]["id"] == json!(a.id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            view["messages"][1]["reply"]["approval"]["id"],
            json!(a.id),
            "{view}"
        );
        let (status, body) = call(
            &f.state,
            "POST",
            &format!("{base}/approvals/{}", a.id),
            Some(json!({"run": run})),
        )
        .await;
        assert_eq!(status.as_u16(), 200, "{body}");
        answered.push(a.id);
    }
    handle.await.unwrap();
    let (status, _) = call(
        &f.state,
        "POST",
        &format!("{base}/approvals/{}", answered[0]),
        Some(json!({"run": true})),
    )
    .await;
    assert_eq!(status.as_u16(), 404, "an answered question is gone");

    let all = prompts.lock().unwrap().join("\n");
    assert!(all.contains("- run_command"), "offered to the chat");
    assert!(
        all.contains("API_KEY (secret), GREETING"),
        "variables by name"
    );
    assert!(
        all.contains("greet=hello-global key=[secret API_KEY]"),
        "the allowed command ran with the project's variables: {all}"
    );
    assert!(!all.contains(SECRET), "the model never sees the secret");
    assert!(
        all.contains("the person did not allow this command"),
        "the refused one is reported"
    );
    let view = korestra_api::chat::load_session(&pool, f.ctx, f.project, None, session.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages.last().unwrap().reply.clone().unwrap();
    let steps = reply["steps"].to_string();
    let ran = reply["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["outcome"].as_str().unwrap_or("").starts_with("exit code"))
        .count();
    assert_eq!(ran, 1, "only the allowed one ran: {steps}");
    assert!(steps.contains("did not allow"), "{steps}");
    // The refused one opens to the command it was asked to run, and where.
    assert_eq!(
        reply["steps"][1]["command"]["command"],
        "echo REFUSED-MARKER"
    );
    assert_eq!(reply["steps"][1]["command"]["place"], "this machine");
    assert_eq!(reply["sections"][0]["citations"][0]["kind"], "command");
    assert!(reply.get("approval").is_none(), "nothing waits once done");

    // A custom agent: the project's variables, its own winning; no asking.
    let (_, agent) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{pid}/agents"),
        Some(json!({
            "name": "Greeter",
            "instructions": "Print the greeting.",
            // It runs commands: a new agent runs none unless told to.
            "commands": true,
            "allowed_commands": ["*"],
            "variables": [{"name": "GREETING", "secret": false, "value": "hello-agent"}],
        })),
    )
    .await;
    let row = custom_agents::load(
        &pool,
        *f.ctx.tenant_id.as_uuid(),
        pid,
        agent["id"].as_str().unwrap().parse().unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    let (m, prompts) = model(agent_command);
    let (_, handle) = custom_agents::start(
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
            message: "Go".into(),
            attachments: vec![],
            picked: None,
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("an agent's command does not wait for anyone")
        .unwrap();
    let all = prompts.lock().unwrap().join("\n");
    assert!(
        all.contains("greet=hello-agent key=[secret API_KEY]"),
        "the agent's own variable wins, the project's secret is there: {all}"
    );
    assert!(!all.contains(SECRET));
}
