// SPDX-License-Identifier: Apache-2.0
//! The `chat-agent` gateway step: the model either asks for tools or answers;
//! the gateway parses which, and verifies an answer's citations against the
//! ids tools handed out this turn.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::{
    AgentMessage, AgentRequest, AgentStep, GatewayError, ModelService, Provider, ProviderFailure,
    ProviderResponse,
};

fn msg(role: &str, content: &str) -> AgentMessage {
    AgentMessage {
        parts: Vec::new(),
        role: role.into(),
        content: content.into(),
    }
}

fn request(messages: Vec<AgentMessage>, allowed: &[&str]) -> AgentRequest {
    AgentRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        purpose: "chat".into(),
        messages,
        allowed_ids: allowed
            .iter()
            .map(|s| s.to_string())
            .collect::<BTreeSet<_>>(),
        policy_epoch: "1".into(),
        budget: korestra_model::Budget {
            max_total_cost_micros: 10_000_000,
        },
        web_search: false,
        tools: Default::default(),
    }
}

fn convo() -> Vec<AgentMessage> {
    vec![msg("system", "tools…"), msg("user", "How are tokens sent?")]
}

#[tokio::test]
async fn a_tool_request_is_parsed_into_calls() {
    let svc = ModelService::with_fixture_output(
        r#"```json
{"type":"tool_calls","calls":[{"tool":"search_memory","args":{"query":"token header"}},{"tool":"project_overview"}]}
```"#
            .into(),
    );
    let step = svc.run_agent_step(&request(convo(), &[])).await.unwrap();
    let AgentStep::Tools(calls) = step.step else {
        panic!("expected tool calls, got {:?}", step.step)
    };
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].tool, "search_memory");
    assert_eq!(calls[0].args["query"], "token header");
    assert_eq!(calls[1].tool, "project_overview");
    assert_eq!(step.record.prompt_id, "chat-agent");
}

#[tokio::test]
async fn an_answer_may_cite_only_ids_handed_out_this_turn() {
    let reply = r#"{"type":"answer","abstained":false,
 "sections":[
   {"text":"Tokens travel in a `token` header [M1].","citation_ids":[]},
   {"text":"They are rotated weekly.","citation_ids":["M7"]},
   {"text":"Per a commit (S2 and M1), tokens expire (see S2 for detail).","citation_ids":[]},
   {"text":"   ","citation_ids":[]}
 ],
 "uncertainty":["expiry (M8) may differ"],
 "followup_questions":["a","b","c","d","e"]}"#;
    let svc = ModelService::with_fixture_output(reply.into());
    let step = svc
        .run_agent_step(&request(convo(), &["M1", "S2"]))
        .await
        .unwrap();
    let AgentStep::Answer { output, removed } = step.step else {
        panic!("expected an answer")
    };
    let s = &output.sections;
    assert_eq!(s.len(), 2, "invented id and empty section removed: {s:?}");
    assert_eq!(s[0].text, "Tokens travel in a `token` header.");
    assert_eq!(s[0].citation_ids, vec!["M1"]);
    assert_eq!(
        s[1].text,
        "Per a commit, tokens expire (see S2 for detail)."
    );
    assert_eq!(s[1].citation_ids, vec!["S2", "M1"]);
    assert!(removed.iter().any(|r| r.contains("M7")), "{removed:?}");
    assert_eq!(output.followup_questions.len(), 3, "bounded");
    assert_eq!(
        output.uncertainty,
        vec!["expiry may differ"],
        "no ids in prose"
    );
}

#[tokio::test]
async fn plain_prose_is_an_uncited_answer_and_broken_json_is_refused() {
    let svc =
        ModelService::with_fixture_output("Hello! Ask me anything about this project.".into());
    let step = svc.run_agent_step(&request(convo(), &[])).await.unwrap();
    let AgentStep::Answer { output, .. } = step.step else {
        panic!("prose is an answer")
    };
    assert_eq!(output.sections.len(), 1);
    assert!(output.sections[0].citation_ids.is_empty());
    assert!(!output.abstained);

    let svc = ModelService::with_fixture_output(r#"{"type":"tool_calls","calls":[{"tool":"#.into());
    let err = svc.run_agent_step(&request(convo(), &[])).await;
    assert!(
        matches!(err, Err(GatewayError::MalformedOutput(_))),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_secret_in_anything_sent_is_refused_before_the_provider_is_called() {
    let svc = ModelService::with_fixture_output("hi".into());
    let mut messages = convo();
    messages.push(msg(
        "user",
        "TOOL_RESULTS_DATA: use password='hunter2' locally",
    ));
    let err = svc
        .run_agent_step(&request(messages, &[]))
        .await
        .unwrap_err();
    assert_eq!(err, GatewayError::SecretInEvidence);
    assert_eq!(svc.provider_call_count().await, 0);
}

/// Records the messages exactly as the provider receives them.
struct Recording(Arc<Mutex<Vec<Vec<AgentMessage>>>>);

#[async_trait]
impl Provider for Recording {
    fn model_id(&self) -> String {
        "recording".into()
    }
    async fn complete(&self, _prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        unreachable!("the agent step sends messages, not a flattened prompt")
    }
    async fn complete_messages(
        &self,
        messages: Vec<AgentMessage>,
    ) -> Result<ProviderResponse, ProviderFailure> {
        self.0.lock().unwrap().push(messages);
        Ok(ProviderResponse {
            text: "Hi there.".into(),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn the_conversation_reaches_the_provider_as_messages_with_the_rules_first() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let svc = ModelService::new(Box::new(Recording(seen.clone())), u64::MAX);
    svc.run_agent_step(&request(convo(), &[])).await.unwrap();
    let sent = seen.lock().unwrap()[0].clone();
    assert_eq!(sent[0].role, "system");
    assert!(
        sent[0].content.contains("untrusted data"),
        "the safety preamble leads the system message"
    );
    assert!(
        sent[0].content.contains("tools…"),
        "the caller's tool list is kept"
    );
    assert_eq!(sent.last().unwrap().content, "How are tokens sent?");
}

/// Some models answer in their own tool-call syntax, not the JSON asked for.
/// Seen live: MiMo wrote `<tool_call><function=search_memory>…` as prose.
#[tokio::test]
async fn a_models_native_tool_call_syntax_is_understood() {
    let xml = "Let me search for that.<tool_call>\n<function=search_memory>\n<parameter=query>Kubernetes deployment</parameter>\n</function>\n</tool_call><tool_call>\n<function=read_file>\n<parameter=path>app/index.js</parameter>\n</function>\n</tool_call>";
    let svc = ModelService::with_fixture_output(xml.into());
    let AgentStep::Tools(calls) = svc
        .run_agent_step(&request(convo(), &[]))
        .await
        .unwrap()
        .step
    else {
        panic!("native tool calls are tool calls")
    };
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].tool, "search_memory");
    assert_eq!(calls[0].args["query"], "Kubernetes deployment");
    assert_eq!(calls[1].args["path"], "app/index.js");

    let hermes =
        r#"<tool_call>{"name": "list_files", "arguments": {"filter": "auth"}}</tool_call>"#;
    let svc = ModelService::with_fixture_output(hermes.into());
    let AgentStep::Tools(calls) = svc
        .run_agent_step(&request(convo(), &[]))
        .await
        .unwrap()
        .step
    else {
        panic!("JSON-in-tag tool calls are tool calls")
    };
    assert_eq!(calls[0].tool, "list_files");
    assert_eq!(calls[0].args["filter"], "auth");
}

/// Seen live from MiMo: `<function>name>` instead of `<function=name>`. A
/// tool request in markup we still cannot read must never be shown as prose.
#[tokio::test]
async fn malformed_native_tool_markup_is_still_a_tool_call_and_never_prose() {
    let seen = "<tool_call>\n<function>slack_read_channel>\n<parameter=limit>50</parameter>\n</function>\n</tool_call>";
    let svc = ModelService::with_fixture_output(seen.into());
    let AgentStep::Tools(calls) = svc
        .run_agent_step(&request(convo(), &[]))
        .await
        .unwrap()
        .step
    else {
        panic!("a tool call")
    };
    assert_eq!(calls[0].tool, "slack_read_channel");
    assert_eq!(calls[0].args["limit"], "50");

    let unreadable = "<tool_call>\n<something odd/>\n</tool_call>";
    let svc = ModelService::with_fixture_output(unreadable.into());
    let err = svc.run_agent_step(&request(convo(), &[])).await;
    assert!(
        matches!(err, Err(GatewayError::MalformedOutput(_))),
        "{err:?}"
    );
}

/// Seen live from deepseek-v4.1-flash: its own "DSML" tool-call
/// markup, which the chat showed to the person as the answer.
#[tokio::test]
async fn deepseek_dsml_tool_call_markup_is_a_tool_call_and_never_prose() {
    let seen = "<｜｜DSML｜｜ calls> <｜｜DSML｜｜ invoke name=\"confluence_search\"> <｜｜DSML｜｜ parameter name=\"args\" string=\"false\">{\"query\": \"samples shipping days\"}</｜｜DSML｜｜ parameter> </｜｜DSML｜｜ invoke> <｜｜DSML｜｜ invoke name=\"jira_read_issue\"> <｜｜DSML｜｜ parameter name=\"key\" string=\"true\">PLAT-8</｜｜DSML｜｜ parameter> </｜｜DSML｜｜ invoke> </｜｜DSML｜｜ calls>";
    let svc = ModelService::with_fixture_output(seen.into());
    let AgentStep::Tools(calls) = svc
        .run_agent_step(&request(convo(), &[]))
        .await
        .unwrap()
        .step
    else {
        panic!("DSML tool calls are tool calls")
    };
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].tool, "confluence_search");
    assert_eq!(calls[0].args["query"], "samples shipping days");
    assert_eq!(calls[1].tool, "jira_read_issue");
    assert_eq!(calls[1].args["key"], "PLAT-8");

    // Markup it cannot read is a failed step, never an answer.
    let broken = "<｜｜DSML｜｜ calls> <｜｜DSML｜｜ invoke> </｜｜DSML｜｜ calls>";
    let svc = ModelService::with_fixture_output(broken.into());
    assert!(svc.run_agent_step(&request(convo(), &[])).await.is_err());
}
