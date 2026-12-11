// SPDX-License-Identifier: Apache-2.0
//! A custom agent's step whose model failed,
//! local mode on a real ledger. A failed step once printed lines of memory
//! after "The model could not compose a reply (provider failure: the provider
//! answered with no text (after 2 attempts)); this is approved memory only."
//!
//! * the run's reply says the step failed and why, and that "continue" picks it up —
//!   no lines of project memory;
//! * the model is asked once (an output-limit failure is not retried) and the thinking
//!   it was billed for is in the turn's usage;
//! * a plain chat with the same model still falls back to approved memory.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use korestra_model::{ModelService, Provider, ProviderFailure, ProviderResponse, TokenUsage};
use serde_json::{json, Value};

use korestra_api::custom_agents;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

/// Runs a command, then thinks until its output allowance runs out.
struct ThinksToTheLimit {
    calls: Arc<Mutex<u32>>,
}

#[async_trait]
impl Provider for ThinksToTheLimit {
    fn model_id(&self) -> String {
        "us.anthropic.claude-opus-5-5".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        *self.calls.lock().unwrap() += 1;
        if steps_so_far(&prompt) == 0 {
            return Ok(ProviderResponse {
                text: tools(json!([{"tool": "run_command", "args": {"command": "echo checked"}}])),
                cost_micros: 1,
                total_tokens: None,
                usage: TokenUsage {
                    input: 1_000,
                    output: 50,
                    ..Default::default()
                },
            });
        }
        Err(ProviderFailure::OutputLimit {
            allowed: Some(128_000),
            model_max: Some(128_000),
            usage: TokenUsage {
                input: 3_000,
                output: 128_000,
                ..Default::default()
            },
        })
    }
}

fn thinking_model() -> (ModelService, Arc<Mutex<u32>>) {
    let calls = Arc::new(Mutex::new(0));
    let provider = ThinksToTheLimit {
        calls: calls.clone(),
    };
    (
        ModelService::new(Box::new(provider), u64::MAX).with_max_attempts(2),
        calls,
    )
}

#[tokio::test]
async fn a_custom_agents_failed_step_says_so_and_shows_no_memory() {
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
        Some(json!({
            "name": "Token header checker",
            "description": "Checks how clients send the token",
            "instructions": "Check how API clients send the JWT token header.",
            "allowed_commands": ["echo"],
            "max_calls": 10,
            "variables": [],
        })),
    )
    .await;
    assert_eq!(status.as_u16(), 201, "{created}");
    let agent = created["id"].as_str().unwrap().parse().unwrap();
    let row = custom_agents::load(&pool, tenant, pid, agent)
        .await
        .unwrap()
        .unwrap();

    let (m, calls) = thinking_model();
    let (session, handle) = custom_agents::start(korestra_api::OwnedRunCtx { pool: pool.clone(), evidence: f.state.evidence.clone(), model: Some((
            m,
            "us.anthropic.claude-opus-5-5".into(),
            Some("xhigh".into()),
        )), live: None, context: f.ctx, project: f.project, scope: None }, korestra_api::custom_agents::AgentStart { row: &row, trigger: "manual", schedule: None, message: // Words of the project's approved memory: the old fallback matched them.
        "How must API clients send the JWT token header?".into(), attachments: vec![], picked: None })
    .await
    .expect("the run starts");
    handle.await.unwrap();

    assert_eq!(
        *calls.lock().unwrap(),
        2,
        "one call for the command, one that thought to its limit — not asked again"
    );
    let view = korestra_api::chat::load_session(&pool, f.ctx, f.project, None, session.id)
        .await
        .unwrap()
        .unwrap();
    let reply: Value = view.messages.last().unwrap().reply.clone().unwrap();
    assert_eq!(reply["mode"], "none", "{reply}");
    let said = reply["sections"][0]["text"].as_str().unwrap_or("");
    assert!(
        said.contains("could not finish this step") && said.contains("whole output allowance"),
        "says the step failed and why: {said}"
    );
    assert!(said.contains("continue"), "says how to go on: {said}");
    let shown = reply.to_string();
    assert!(
        !shown.contains("approved memory") && !shown.contains("`token` request header"),
        "no lines of project memory: {shown}"
    );
    assert_eq!(
        reply["steps"].as_array().map(Vec::len),
        Some(1),
        "the command it ran is kept: {reply}"
    );
    assert_eq!(
        reply["usage"]["usage"]["output"], 128_050,
        "the thinking it was billed for is counted: {reply}"
    );

    // A plain chat with the same model still answers from approved memory.
    let (m, _) = thinking_model();
    let chat = korestra_api::chat::chat_turn(
        turn(&f, Some((&m, "us.anthropic.claude-opus-5-5")), None, None),
        &korestra_api::chat::ChatInput {
            message: "How must API clients send the JWT token header?".into(),
            history: vec![],
            include_sources: false,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(chat.mode, "extractive");
    assert!(
        chat.notes
            .iter()
            .any(|n| n.contains("whole output allowance") && n.contains("approved memory only")),
        "{:?}",
        chat.notes
    );
}
