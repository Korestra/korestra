// SPDX-License-Identifier: Apache-2.0
//! A chat's agent proposals carry values, and change agents: `propose_agent`
//! gives the first values of variables and secrets, and a tool proposes a
//! change to an agent.
//!
//! * `propose_agent` with values: the card shows a plain value, never a
//!   secret one; nothing the model wrote is stored in the clear; Apply sets
//!   both; a variable without a value is still to be filled in;
//! * a hidden stand-in (`[secret NAME]`) is refused as a value;
//! * `list_agents` shows a definition without any value;
//! * `propose_agent_change` merges only what it names onto the agent as it
//!   is at Apply: instructions replaced, a value changed, a secret rotated, a
//!   variable added and one removed, the allow-list kept;
//! * a change to an agent that does not exist is refused.

use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::custom_agents;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const SECRET: &str = "tok-SECRET-1234567";
const NEW_SECRET: &str = "rpt-NEWSECRET-98765";
const ROTATED: &str = "tok-ROTATED-55555";

fn deploy_agent() -> Value {
    json!({
        "name": "Deploy checker",
        "description": "Says whether staging is healthy",
        "instructions": "Check the staging deployment: print the host, then report health.",
        "allowed_commands": ["echo"],
        "variables": [
            {"name": "DEPLOY_HOST", "secret": false, "value": "staging.example"},
            {"name": "API_TOKEN", "secret": true, "value": SECRET},
            {"name": "OLD_VAR", "secret": false, "value": "old"},
        ],
    })
}

fn respond(prompt: &str) -> String {
    let question = question_of(prompt);
    let step = steps_so_far(prompt);
    if question.contains("weekly report") {
        if step == 0 {
            return tools(json!([
                {"tool": "propose_agent", "args": {
                    "name": "Weekly report",
                    "description": "Writes the week's report",
                    "instructions": "Every Monday, summarise what changed last week as a report file.",
                    "commands": false,
                    "variables": [
                        {"name": "REPORT_CHANNEL", "secret": false, "value": "#weekly"},
                        {"name": "REPORT_TOKEN", "secret": true, "value": NEW_SECRET},
                        {"name": "LATER", "secret": false},
                        {"name": "OPT_HOOK", "secret": true, "optional": true},
                    ],
                }},
                {"tool": "propose_agent", "args": {
                    "name": "Copycat",
                    "instructions": "Reuse the deploy token.",
                    "variables": [{"name": "TOKEN", "secret": true, "value": "[secret API_TOKEN]"}],
                }},
            ]));
        }
        return answer(json!([{"text": "Apply the card to create it.", "citation_ids": []}]));
    }
    match step {
        0 => tools(json!([{"tool": "list_agents", "args": {"name": "Deploy checker"}}])),
        1 => tools(json!([
            {"tool": "propose_agent_change", "args": {
                "agent": "deploy checker",
                "instructions": "Check PRODUCTION: print the host, then report health and latency.",
                "variables": [
                    {"name": "DEPLOY_HOST", "value": "prod.example"},
                    {"name": "API_TOKEN", "value": ROTATED},
                    {"name": "OLD_VAR", "remove": true},
                    {"name": "REGION", "secret": false, "value": "eu-west-1"},
                ],
                "why": "the person moved it to production",
            }},
            {"tool": "propose_agent_change", "args": {"agent": "Nope", "description": "x"}},
        ])),
        _ => answer(json!([{"text": "Apply the card to change it.", "citation_ids": []}])),
    }
}

async fn ask(f: &Fixture, question: &str) -> (Uuid, Value) {
    let chat = korestra_api::chat::create_session(&f.pg.pool, f.ctx, f.project, question)
        .await
        .unwrap();
    let (m, _) = model(respond);
    korestra_api::chat::start_turn(
        korestra_api::OwnedRunCtx {
            pool: f.pg.pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        chat.id,
        question.into(),
        korestra_api::chat::TurnOptions {
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let view = korestra_api::chat::load_session(&f.pg.pool, f.ctx, f.project, None, chat.id)
        .await
        .unwrap()
        .unwrap();
    (
        chat.id,
        view.messages.last().unwrap().reply.clone().unwrap(),
    )
}

async fn payload_of(f: &Fixture, action: &str) -> String {
    let v: Value = sqlx::query_scalar("SELECT payload FROM chat_actions WHERE id = $1")
        .bind(Uuid::parse_str(action).unwrap())
        .fetch_one(&f.pg.pool)
        .await
        .unwrap();
    v.to_string()
}

#[tokio::test]
async fn a_chat_proposes_agents_with_values_and_changes_them() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    korestra_api::connections::register_data_dir(&f.dir);
    let pool = f.pg.pool.clone();
    let tenant = *f.ctx.tenant_id.as_uuid();
    let pid = *f.project.as_uuid();
    let base = format!("/api/v1/projects/{pid}/agents");
    let (status, created) = call(&f.state, "POST", &base, Some(deploy_agent())).await;
    assert_eq!(status.as_u16(), 201, "{created}");
    let deploy: Uuid = created["id"].as_str().unwrap().parse().unwrap();

    // ---- propose_agent with values ----
    let (_, reply) = ask(&f, "Turn this into an agent that writes the weekly report").await;
    let actions = reply["actions"].as_array().cloned().unwrap_or_default();
    assert_eq!(actions.len(), 1, "the stand-in value was refused: {reply}");
    let action = &actions[0];
    assert_eq!(action["kind"], "create_agent", "{reply}");
    let summary = action["summary"].as_str().unwrap();
    assert!(
        summary.contains("#weekly"),
        "a plain value is on the card: {summary}"
    );
    assert!(summary.contains("REPORT_TOKEN"), "{summary}");
    assert!(
        summary.contains("LATER"),
        "what is still to fill in: {summary}"
    );
    assert!(
        !reply.to_string().contains(NEW_SECRET),
        "never a secret on the card"
    );
    let preview = &action["preview"];
    assert_eq!(
        preview["instructions"],
        "Every Monday, summarise what changed last week as a report file."
    );
    let pvars = preview["variables"].as_array().expect("preview variables");
    assert!(pvars
        .iter()
        .any(|v| v["name"] == "REPORT_CHANNEL" && v["value"] == "#weekly"));
    assert!(pvars
        .iter()
        .any(|v| v["name"] == "REPORT_TOKEN" && v["value"] == custom_agents::HIDDEN));
    assert!(pvars
        .iter()
        .any(|v| v["name"] == "OPT_HOOK" && v["optional"] == true && v["set"] == false));
    let stored = payload_of(&f, action["id"].as_str().unwrap()).await;
    assert!(
        !stored.contains(NEW_SECRET) && !stored.contains("#weekly"),
        "the proposal is sealed in its record: {stored}"
    );
    let (status, applied) = call(
        &f.state,
        "POST",
        &format!(
            "/api/v1/projects/{pid}/chat-actions/{}/apply",
            action["id"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{applied}");
    let (_, listed) = call(&f.state, "GET", &base, None).await;
    let made = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "Weekly report")
        .cloned()
        .expect("created on Apply");
    assert_eq!(made["missing"], json!(["LATER"]), "{made}");
    assert!(!made.to_string().contains(NEW_SECRET));
    let channel = made["variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "REPORT_CHANNEL")
        .cloned()
        .unwrap();
    assert_eq!(channel["value"], "#weekly");
    // The person fills in the one left, on the Agents page; the secret is kept.
    let mut body = made.clone();
    for v in body["variables"].as_array_mut().unwrap() {
        if v["name"] == "LATER" {
            v["value"] = json!("filled");
        }
    }
    body["mcp_servers"] = Value::Null;
    let weekly = made["id"].as_str().unwrap();
    let (status, saved) = call(&f.state, "PUT", &format!("{base}/{weekly}"), Some(body)).await;
    assert_eq!(status.as_u16(), 200, "{saved}");
    let spec = custom_agents::load_spec(&pool, tenant, pid, weekly.parse().unwrap(), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        spec.variables["REPORT_TOKEN"], NEW_SECRET,
        "the proposed secret"
    );
    assert!(spec.secret_names.contains("REPORT_TOKEN"));
    assert!(
        !spec.variables.contains_key("OPT_HOOK"),
        "unset optional variable is not set to empty string in command env"
    );
    assert!(spec.unset_optional.contains("OPT_HOOK"));

    // An agent with >20k instructions and only an unset optional file variable is ready at once.
    let long_instructions = "Check rollout telemetry across zones.\n".repeat(800);
    assert!(long_instructions.chars().count() > 25_000);
    let (status, big_agent) = call(
        &f.state,
        "POST",
        &base,
        Some(json!({
            "name": "Long runbook",
            "instructions": long_instructions,
            "variables": [
                {"name": "EXTRA_KUBECONFIG", "secret": true, "file": true, "optional": true}
            ],
        })),
    )
    .await;
    assert_eq!(status.as_u16(), 201, "{big_agent}");
    assert_eq!(big_agent["ready"], true, "{big_agent}");
    assert_eq!(big_agent["missing"], json!([]), "{big_agent}");
    let big_spec = custom_agents::load_spec(
        &pool,
        tenant,
        pid,
        big_agent["id"].as_str().unwrap().parse().unwrap(),
        false,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!big_spec.files.contains("EXTRA_KUBECONFIG"));
    assert!(big_spec.unset_optional.contains("EXTRA_KUBECONFIG"));

    // ---- list_agents, then propose_agent_change ----
    let (_, reply) = ask(&f, "Point the deploy checker at production instead").await;
    let prompts_saw = reply.to_string();
    assert!(!prompts_saw.contains(SECRET));
    let actions = reply["actions"].as_array().cloned().unwrap_or_default();
    assert_eq!(actions.len(), 1, "a change to no agent is refused: {reply}");
    let action = &actions[0];
    assert_eq!(action["kind"], "update_agent", "{reply}");
    let summary = action["summary"].as_str().unwrap();
    for word in [
        "Deploy checker",
        "instructions",
        "prod.example",
        "API_TOKEN",
        "OLD_VAR",
        "REGION",
    ] {
        assert!(summary.contains(word), "{word} in {summary}");
    }
    assert!(!summary.contains(ROTATED));
    assert_eq!(
        action["preview"]["instructions"],
        "Check PRODUCTION: print the host, then report health and latency."
    );
    let upd_vars = action["preview"]["variables"].as_array().unwrap();
    assert!(upd_vars
        .iter()
        .any(|v| v["name"] == "DEPLOY_HOST" && v["value"] == "prod.example"));
    assert!(upd_vars
        .iter()
        .any(|v| v["name"] == "API_TOKEN" && v["value"] == custom_agents::HIDDEN));
    let stored = payload_of(&f, action["id"].as_str().unwrap()).await;
    assert!(!stored.contains(ROTATED), "sealed: {stored}");
    // Nothing changed before Apply.
    let before = custom_agents::load_spec(&pool, tenant, pid, deploy, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before.variables["API_TOKEN"], SECRET);
    let (status, applied) = call(
        &f.state,
        "POST",
        &format!(
            "/api/v1/projects/{pid}/chat-actions/{}/apply",
            action["id"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(status.as_u16(), 200, "{applied}");
    let after = custom_agents::load_spec(&pool, tenant, pid, deploy, false)
        .await
        .unwrap()
        .unwrap();
    assert!(
        after.instructions.contains("PRODUCTION"),
        "{}",
        after.instructions
    );
    assert_eq!(
        after.allowed,
        vec!["echo".to_string()],
        "unnamed fields kept"
    );
    assert_eq!(after.variables["DEPLOY_HOST"], "prod.example");
    assert_eq!(after.variables["API_TOKEN"], ROTATED);
    assert!(after.secret_names.contains("API_TOKEN"), "still secret");
    assert_eq!(after.variables["REGION"], "eu-west-1");
    assert!(!after.variables.contains_key("OLD_VAR"));
    assert_eq!(after.name, "Deploy checker");
}

/// What `list_agents` hands the model: the definition, no value.
#[tokio::test]
async fn list_agents_shows_no_value() {
    let f = fixture().await;
    korestra_api::connections::use_memory_secrets();
    korestra_api::connections::register_data_dir(&f.dir);
    let pid = *f.project.as_uuid();
    let (status, _) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{pid}/agents"),
        Some(deploy_agent()),
    )
    .await;
    assert_eq!(status.as_u16(), 201);
    let (m, prompts) = model(respond);
    let chat = korestra_api::chat::create_session(&f.pg.pool, f.ctx, f.project, "change")
        .await
        .unwrap();
    korestra_api::chat::start_turn(
        korestra_api::OwnedRunCtx {
            pool: f.pg.pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        chat.id,
        "Point the deploy checker at production instead".into(),
        korestra_api::chat::TurnOptions {
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let prompts = prompts.lock().unwrap().clone();
    let seen = tool_results(prompts.last().unwrap());
    let listed = seen
        .iter()
        .find(|r| r["tool"] == "list_agents")
        .expect("list_agents ran")
        .to_string();
    assert!(listed.contains("Check the staging deployment"), "{listed}");
    assert!(listed.contains("API_TOKEN") && listed.contains("DEPLOY_HOST"));
    assert!(
        !listed.contains(SECRET) && !listed.contains("staging.example"),
        "no value reaches the model: {listed}"
    );
    let refused = seen
        .iter()
        .find(|r| r["tool"] == "propose_agent_change" && r["args"]["agent"] == "Nope")
        .expect("tried")
        .to_string();
    assert!(refused.contains("error"), "{refused}");
}
