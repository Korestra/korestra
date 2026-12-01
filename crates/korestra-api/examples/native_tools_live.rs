// SPDX-License-Identifier: Apache-2.0
//! Native tool calls against the configured chat provider:
//! one chat-agent step offered two tools natively,
//! then the results sent back as native tool results, then the answer. Prints
//! whether the tools went natively, what was called and whether the answer
//! cites the result — never a key, never the answer's text.
//!
//! ```text
//! set -a; . ../.env; set +a
//! cargo run -p korestra-api --example native_tools_live -- [model] [effort]
//! ```

use std::sync::Arc;

use korestra_api::llm::{LlmSettings, Role};
use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::{AgentMessage, AgentRequest, AgentStep, StreamSink, ToolSet};

const GUIDE: &str = "CONNECTORS — none: this drill reads only its memory.\n\
Tools available now:\n\
- search_memory {\"query\": \"keywords\"}: reviewed, approved project memory. Returns M items.\n\
- project_overview {}: the project's name and how much is known.\n\
\nThe project is \"Kiln\". Only these tools exist.";

fn msg(role: &str, content: &str) -> AgentMessage {
    AgentMessage {
        parts: Vec::new(),
        role: role.into(),
        content: content.into(),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut settings = LlmSettings::from_env(Role::Chat)?.ok_or("no chat model is configured")?;
    let mut args = std::env::args().skip(1);
    if let Some(model) = args.next() {
        settings = settings.with_model(&model);
    }
    if let Some(effort) = args.next() {
        settings = settings.with_effort(effort.parse::<korestra_model::Effort>().ok());
    }
    println!("model {}", settings.describe());
    let service = settings.build();
    let text_mode = korestra_domain::environment::var("TEXT").is_ok_and(|v| v == "1");
    let system = if text_mode {
        format!(
            "{}{GUIDE}\n\nPROJECT BRIEF: the Kiln project.",
            korestra_model::TEXT_CALL_FORMAT
        )
    } else {
        "PROJECT BRIEF: the Kiln project.".to_string()
    };
    let request = |messages: Vec<AgentMessage>| AgentRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        purpose: "native-tools-drill".into(),
        messages,
        allowed_ids: ["M1".to_string()].into(),
        policy_epoch: "drill".into(),
        budget: korestra_model::Budget {
            max_total_cost_micros: u64::MAX,
        },
        web_search: false,
        // `TEXT=1`: the tools as text in the system message, as before.
        tools: if text_mode {
            ToolSet::default()
        } else {
            ToolSet::from_guide(GUIDE)
        },
    };
    let mut messages = vec![
        msg("system", &system),
        msg(
            "user",
            "When does the kiln restart? Look it up in project memory and the overview at once.",
        ),
    ];
    let quiet: StreamSink = Arc::new(|_| {});
    let mut pass = 0;
    let mut fail = 0;
    let mut check = |ok: bool, what: &str| {
        println!("{} {what}", if ok { "PASS" } else { "FAIL" });
        if ok {
            pass += 1
        } else {
            fail += 1
        }
    };
    let first = service
        .run_agent_step_streaming(&request(messages.clone()), quiet.clone())
        .await?;
    let calls = match &first.step {
        AgentStep::Tools(calls) => calls.clone(),
        AgentStep::Answer { .. } => vec![],
    };
    check(!calls.is_empty(), "step 1 asked for tools");
    let names: Vec<&str> = calls.iter().map(|c| c.tool.as_str()).collect();
    println!("  calls: {names:?}");
    check(
        names.contains(&"search_memory"),
        "search_memory was called by its own name",
    );
    let raw: serde_json::Value = serde_json::from_str(&first.raw).unwrap_or_default();
    check(
        raw["type"] == "tool_calls",
        concat!(
            "the native calls came back in ",
            korestra_domain::product!(),
            "'s call format"
        ),
    );
    // Korestra writes native calls down itself (keys in order: "calls" first); a
    // model given the tools as text writes its own JSON.
    check(
        first.raw.starts_with("{\"calls\"") != text_mode,
        if text_mode {
            "the calls were written as text"
        } else {
            "the calls were native (not the text fallback)"
        },
    );
    messages.push(msg("assistant", &first.raw));
    let results: Vec<serde_json::Value> = calls
        .iter()
        .map(|c| match c.tool.as_str() {
            "search_memory" => serde_json::json!({"tool": c.tool, "result": {"items": [
                {"id": "M1", "statement": "The kiln restarts every Sunday at 02:00, after the nightly backup."}]}}),
            _ => serde_json::json!({"tool": c.tool, "result": {"name": "Kiln", "approved": 1}}),
        })
        .collect();
    messages.push(msg(
        "user",
        &format!("TOOL_RESULTS_DATA: {}", serde_json::to_string(&results)?),
    ));
    let second = service
        .run_agent_step_streaming(&request(messages), quiet)
        .await?;
    match &second.step {
        AgentStep::Answer { output, .. } => {
            check(true, "step 2 answered from the native tool results");
            check(
                output
                    .sections
                    .iter()
                    .any(|s| s.citation_ids.iter().any(|c| c == "M1")),
                "the answer cites M1",
            );
        }
        AgentStep::Tools(more) => {
            check(false, "step 2 answered from the native tool results");
            println!(
                "  asked again: {:?}",
                more.iter().map(|c| &c.tool).collect::<Vec<_>>()
            );
        }
    }
    let used = service.usage();
    println!(
        "tokens: input {} (cache read {}, cache write {}), output {}; {pass} passed, {fail} failed",
        used.input, used.cache_read, used.cache_write, used.output
    );
    if fail > 0 {
        std::process::exit(1);
    }
    Ok(())
}
