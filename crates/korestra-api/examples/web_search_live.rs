// SPDX-License-Identifier: Apache-2.0
//! One chat-agent step with and without the model's own web search, through
//! the configured chat provider.
//! Prints token counts, how many searches the stream reported and
//! whether the answer names a version — never a key, never the answer.
//!
//! ```text
//! set -a;.../.env; set +a
//! cargo run -p korestra-api --example web_search_live -- [model]
//! ```

use std::sync::{Arc, Mutex};

use korestra_api::llm::{LlmSettings, Role};
use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::{AgentMessage, AgentRequest, AgentStep, StreamEvent, StreamSink};

const QUESTION: &str = "Search the web: what is the version number of the newest stable Rust \
release announced on blog.rust-lang.org, and on what date was it released?";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut settings = LlmSettings::from_env(Role::Chat)?.ok_or("no chat model is configured")?;
    if let Some(model) = std::env::args().nth(1) {
        settings = settings.with_model(&model);
    }
    println!(
        "model {} — web search: {}",
        settings.describe(),
        settings.web_search_note()
    );
    for web_search in [false, true] {
        let service = settings.build();
        let request = AgentRequest {
            context: RequestContext::new(TenantId::new(), PrincipalId::new()),
            purpose: "web-search-drill".into(),
            messages: vec![
                AgentMessage {
                    parts: Vec::new(),
                    role: "system".into(),
                    content: concat!(
                        "No ",
                        korestra_domain::product!(),
                        " tools are available in this drill: answer at once."
                    )
                    .into(),
                },
                AgentMessage {
                    parts: Vec::new(),
                    role: "user".into(),
                    content: QUESTION.into(),
                },
            ],
            allowed_ids: Default::default(),
            policy_epoch: "drill".into(),
            budget: korestra_model::Budget {
                max_total_cost_micros: u64::MAX,
            },
            web_search,
            tools: Default::default(),
        };
        let searches = Arc::new(Mutex::new(0usize));
        let seen = searches.clone();
        let sink: StreamSink = Arc::new(move |e: StreamEvent| {
            if matches!(e, StreamEvent::WebSearch) {
                *seen.lock().unwrap() += 1;
            }
        });
        let before = service.usage();
        let step = service.run_agent_step_streaming(&request, sink).await;
        let used = service.usage();
        let text = match &step {
            Ok(s) => match &s.step {
                AgentStep::Answer { output, .. } => output
                    .sections
                    .iter()
                    .map(|x| x.text.clone())
                    .collect::<Vec<_>>()
                    .join(" "),
                AgentStep::Tools(_) => String::from("(asked for tools)"),
            },
            Err(e) => format!("(failed: {e})"),
        };
        let version = text
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .any(|w| w.starts_with("1.") && w.matches('.').count() >= 1 && w.len() >= 4);
        println!(
            "web_search={web_search}: input {} tokens, output {} tokens, searches reported {}, \
             answered {}, names a version {version}",
            used.input.saturating_sub(before.input),
            used.output.saturating_sub(before.output),
            searches.lock().unwrap(),
            step.is_ok(),
        );
    }
    Ok(())
}
