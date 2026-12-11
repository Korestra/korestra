// SPDX-License-Identifier: Apache-2.0
//! Custom agents, local mode on a real
//! ledger: "Agent will run in loops same as we doing right now but it will
//! be very focused. It can execute commands … each agent will also comes
//! with its own environment variables and secrets … chat mode will add blank
//! values and user need to add actual value".
//!
//! * an agent is defined with variables (a secret one sealed, never shown
//!   back) and an allow-list;
//! * a run is a chat bound to the agent: its instructions lead the turn, it
//!   runs commands on this machine with its variables, the model never sees a
//!   secret value, a command outside the allow-list does not run, and the
//!   answer cites what ran;
//! * runs are listed under the agent, not among chats;
//! * an agent with a variable without a value does not run;
//! * an agent carrying a tag that chooses another place runs nothing here;
//! * a chat proposes an agent; Apply creates it, a variable it gave no value
//!   left blank;
//! * a due schedule starts one run, once.

use serde_json::json;
use uuid::Uuid;

use korestra_api::custom_agents;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

/// The model reads files, images and videos in every mode. A custom agent's command writes a file — a screenshot, a
/// report — and `"show"` brings it back with the output: its text, or the
/// picture itself for a model that looks at pictures. Only a file inside the
/// command's own folder.
fn takes_a_screenshot(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "run_command", "args": {
                "command": format!("echo {} | base64 -d > shot.png", chat_fixture::PNG_1X1),
                "show": "shot.png"}},
            {"tool": "run_command", "args": {
                "command": "printf 'REPORT-MARKER all green\\n' > out/report.txt",
                "show": "out/report.txt"}},
            {"tool": "run_command", "args": {"command": "true", "show": "../../../../etc/hostname"}},
        ]));
    }
    answer(json!([{"text": "Done.", "citation_ids": []}]))
}

#[tokio::test]
async fn a_command_shows_the_file_it_wrote() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    korestra_api::connections::register_data_dir(&f.dir);
    let pool = f.pg.pool.clone();
    let tenant = *f.ctx.tenant_id.as_uuid();
    let pid = *f.project.as_uuid();
    let (status, created) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{pid}/agents"),
        // It runs commands: a new agent runs none unless told to.
        Some(
            json!({"name": "Screens", "instructions": "Take screenshots.", "max_calls": 5,
                    "commands": true, "allowed_commands": ["*"]}),
        ),
    )
    .await;
    assert_eq!(status.as_u16(), 201, "{created}");
    let agent: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    // Its folder, with the sub-folder the report goes to.
    let dir = korestra_api::connections::secrets_key_path()
        .parent()
        .unwrap()
        .join("agents")
        .join(agent.to_string())
        .join("out");
    std::fs::create_dir_all(&dir).unwrap();
    let row = custom_agents::load(&pool, tenant, pid, agent)
        .await
        .unwrap()
        .unwrap();
    let (m, prompts) = model(takes_a_screenshot);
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
            message: "Take a screenshot".into(),
            attachments: vec![],
            picked: None,
        },
    )
    .await
    .expect("the run starts");
    handle.await.unwrap();
    let sent = prompts.lock().unwrap().clone();
    let ran = tool_results(&sent[1]);
    assert!(
        sent[1].contains("[attached image: shot.png (image/png)]"),
        "the picture went to the model: {ran:?}"
    );
    assert!(
        ran[1]["result"]["file"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("REPORT-MARKER all green"),
        "a text file comes back as text: {}",
        ran[1]["result"]
    );
    assert!(
        ran[2]["result"]["file"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("inside"),
        "only a file inside the command's folder: {}",
        ran[2]["result"]
    );
}
