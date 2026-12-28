// SPDX-License-Identifier: Apache-2.0
//! Native tool calls: the tools of a
//! step go in the provider's own `tools` field, not in the system message;
//! the calls a model makes come back as Korestra's calls; a stored call/result pair
//! goes back as the provider's own tool-call and tool-result turns; a model
//! that refuses tools is asked with them as text from then on.
//!
//! Driven against loopback replays of the documented shapes: OpenAI Chat
//! Completions `tools` / `tool_calls` / `role: tool`, the Responses API's
//! `function_call` / `function_call_output` items, and Bedrock Converse's
//! `toolConfig` / `toolUse` / `toolResult` with Claude's signed
//! `reasoningContent` (AWS, "Use a tool to complete an Amazon Bedrock model
//! response"; Anthropic, "Extended thinking with tool use").

#[path = "support/fake_http.rs"]
mod fake_http;
use fake_http::FakeHttp;
#[path = "support/aws_frames.rs"]
mod aws_frames;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::bedrock::{BedrockConfig, BedrockProvider};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{
    AgentMessage, AgentRequest, AgentStep, ModelService, Provider, StreamSink, ToolSet,
    TEXT_CALL_FORMAT,
};
use serde_json::{json, Value};

const GUIDE: &str = "CONNECTORS — the systems this project uses:\n- GitHub (connected).\n\
Tools available now:\n\
- search_memory {\"query\": \"keywords\"}: reviewed project memory. Returns M items.\n\
- mcp__deep.wiki__ask {\"question\": \"…\"} (may change things): asks DeepWiki.\n\
\nThe project is \"x\". Only these tools exist.";

fn msg(role: &str, content: &str) -> AgentMessage {
    AgentMessage {
        parts: Vec::new(),
        role: role.into(),
        content: content.into(),
    }
}

fn request(messages: Vec<AgentMessage>) -> AgentRequest {
    AgentRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        purpose: "chat".into(),
        messages,
        allowed_ids: BTreeSet::from(["M1".to_string()]),
        policy_epoch: "1".into(),
        budget: korestra_model::Budget {
            max_total_cost_micros: 10_000_000,
        },
        web_search: false,
        tools: ToolSet::from_guide(GUIDE),
    }
}

fn first_turn() -> Vec<AgentMessage> {
    vec![
        msg("system", "PROJECT BRIEF: a kiln."),
        msg("user", "How are tokens sent?"),
    ]
}

fn openai(base: &str, model: &str) -> OpenAiCompatConfig {
    OpenAiCompatConfig {
        base_url: format!("{base}/v1"),
        api_key: "k".into(),
        model: model.into(),
        timeout: Duration::from_secs(5),
    }
}

fn bedrock(base: &str, model: &str) -> BedrockConfig {
    BedrockConfig {
        region: "us-east-1".into(),
        api_key: "bedrock-test-key".into(),
        model: model.into(),
        timeout: Duration::from_secs(5),
        runtime_endpoint: Some(format!("{base}/runtime")),
        control_endpoint: Some(format!("{base}/control")),
        mantle_endpoint: Some(format!("{base}/mantle")),
    }
}

fn service(provider: impl Provider + 'static) -> ModelService {
    ModelService::new(Box::new(provider), 1_000_000_000)
}

fn calls_of(step: &AgentStep) -> Vec<(String, Value)> {
    match step {
        AgentStep::Tools(calls) => calls
            .iter()
            .map(|c| (c.tool.clone(), c.args.clone()))
            .collect(),
        other => panic!("expected tool calls, got {other:?}"),
    }
}

fn system_of(body: &Value) -> String {
    body["messages"][0]["content"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

fn chat_calls() -> String {
    json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null,
        "tool_calls": [
            {"id": "call_a", "type": "function", "function": {"name": "search_memory", "arguments": "{\"query\":\"token header\"}"}},
            {"id": "call_b", "type": "function", "function": {"name": "mcp__deep_wiki__ask", "arguments": "{\"question\":\"jwt?\"}"}}
        ]}}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}})
    .to_string()
}

fn chat_answer(text: &str) -> String {
    json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": text}}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}})
    .to_string()
}

#[tokio::test]
async fn chat_completions_get_the_tools_natively_and_the_calls_come_back_as_korestras() {
    let server = FakeHttp::start(|r| {
        let body = r.json();
        let last = body["messages"].as_array().unwrap().last().unwrap().clone();
        if last["role"] == "tool" {
            (200, chat_answer("Tokens go in the `token` header [M1]."))
        } else {
            (200, chat_calls())
        }
    })
    .await;
    let svc = service(OpenAiCompatProvider::new(openai(
        &server.base,
        "deepseek/deepseek-v4.1-flash",
    )));
    let step = svc.run_agent_step(&request(first_turn())).await.unwrap();
    // Korestra's names, whatever the provider was given.
    assert_eq!(
        calls_of(&step.step),
        vec![
            (
                "search_memory".to_string(),
                json!({"query": "token header"})
            ),
            (
                "mcp__deep.wiki__ask".to_string(),
                json!({"question": "jwt?"})
            ),
        ]
    );
    let first = server.seen()[0].json();
    let tools = first["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["function"]["name"], "search_memory");
    assert_eq!(
        tools[0]["function"]["parameters"]["properties"]["query"]["type"],
        "string"
    );
    assert!(tools[0]["function"]["description"]
        .as_str()
        .unwrap()
        .starts_with("reviewed project memory."));
    assert_eq!(tools[1]["function"]["name"], "mcp__deep_wiki__ask");
    // The system message keeps what is connected, never the tool list.
    let system = system_of(&first);
    assert!(system.contains("- GitHub (connected)."), "{system}");
    assert!(system.contains("PROJECT BRIEF: a kiln."));
    assert!(!system.contains("search_memory {"), "{system}");
    assert!(!system.contains(TEXT_CALL_FORMAT.trim()));

    // The next step: the stored pair goes back as native turns.
    let mut messages = first_turn();
    messages.push(msg("assistant", &step.raw));
    messages.push(msg(
        "user",
        &format!(
            "TOOL_RESULTS_DATA: {}",
            json!([{"tool": "search_memory", "result": {"items": [{"id": "M1"}]}},
                   {"tool": "mcp__deep.wiki__ask", "result": {"error": "offline"}}])
        ),
    ));
    let answer = svc.run_agent_step(&request(messages)).await.unwrap();
    assert!(
        matches!(answer.step, AgentStep::Answer { .. }),
        "{:?}",
        answer.step
    );
    let second = server.seen()[1].json();
    let sent = second["messages"].as_array().unwrap();
    assert_eq!(sent.len(), 5, "{sent:?}");
    assert_eq!(sent[2]["role"], "assistant");
    assert_eq!(sent[2]["content"], Value::Null);
    let ids: Vec<&str> = sent[2]["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        sent[2]["tool_calls"][1]["function"]["name"],
        "mcp__deep_wiki__ask"
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            sent[2]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap()
        )
        .unwrap(),
        json!({"query": "token header"})
    );
    assert_eq!(sent[3]["role"], "tool");
    assert_eq!(sent[3]["tool_call_id"], ids[0]);
    assert!(sent[3]["content"].as_str().unwrap().contains("\"M1\""));
    assert_eq!(sent[4]["role"], "tool");
    assert_eq!(sent[4]["tool_call_id"], ids[1]);
    assert!(sent[4]["content"].as_str().unwrap().contains("offline"));
}

#[tokio::test]
async fn a_streamed_reply_of_tool_call_deltas_is_the_calls() {
    let sse = [
        json!({"choices": [{"delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": "call_a", "type": "function", "function": {"name": "search_memory", "arguments": ""}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"query\":"}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"kiln\"}"}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 1, "id": "call_b", "type": "function", "function": {"name": "mcp__deep_wiki__ask", "arguments": "{}"}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
    ]
    .iter()
    .map(|v| format!("data: {v}\n\n"))
    .collect::<String>()
        + "data: [DONE]\n\n";
    let server = FakeHttp::start(move |_| (200, sse.clone())).await;
    let svc = service(OpenAiCompatProvider::new(openai(
        &server.base,
        "deepseek/deepseek-v4.1-flash",
    )));
    let sink: StreamSink = Arc::new(|_| {});
    let step = svc
        .run_agent_step_streaming(&request(first_turn()), sink)
        .await
        .unwrap();
    assert_eq!(
        calls_of(&step.step),
        vec![
            ("search_memory".to_string(), json!({"query": "kiln"})),
            ("mcp__deep.wiki__ask".to_string(), json!({})),
        ]
    );
    assert_eq!(server.seen()[0].json()["stream"], true);
}

#[tokio::test]
async fn a_model_that_refuses_tools_is_asked_with_them_as_text_from_then_on() {
    let server = FakeHttp::start(|r| {
        if r.json().get("tools").is_some() {
            (
                400,
                r#"{"error":{"message":"This model does not support tools.","type":"invalid_request_error"}}"#
                    .into(),
            )
        } else {
            (200, chat_answer("No tools needed."))
        }
    })
    .await;
    // An endpoint of its own: refusals are remembered per endpoint and model.
    let base = format!("{}/refuses-tools", server.base);
    let provider = OpenAiCompatProvider::new(openai(&base, "acme/no-tools-1"));
    assert!(provider.native_tools());
    let svc = service(provider);
    let step = svc.run_agent_step(&request(first_turn())).await.unwrap();
    assert!(matches!(step.step, AgentStep::Answer { .. }));
    let seen = server.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].json().get("tools").is_some());
    let text = seen[1].json();
    assert!(text.get("tools").is_none());
    let system = system_of(&text);
    assert!(system.contains(TEXT_CALL_FORMAT.trim()), "{system}");
    assert!(system.contains("- search_memory {\"query\": \"keywords\"}: reviewed project memory."));
    // The next provider for the same endpoint and model asks with text at once.
    let next = OpenAiCompatProvider::new(openai(&base, "acme/no-tools-1"));
    assert!(!next.native_tools());
    service(next)
        .run_agent_step(&request(first_turn()))
        .await
        .unwrap();
    assert_eq!(server.seen().len(), 3);
    assert!(server.seen()[2].json().get("tools").is_none());
}

#[tokio::test]
async fn the_responses_api_gets_function_tools_and_items() {
    let server = FakeHttp::start(|r| {
        let input = r.json()["input"].as_array().cloned().unwrap_or_default();
        if input.iter().any(|i| i["type"] == "function_call_output") {
            (200, json!({"status": "completed", "output": [{"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "Done [M1]."}]}],
                "usage": {"input_tokens": 5, "output_tokens": 2, "total_tokens": 7}}).to_string())
        } else {
            (200, json!({"status": "completed", "output": [
                {"type": "reasoning", "summary": []},
                {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "search_memory", "arguments": "{\"query\":\"kiln\"}"}],
                "usage": {"input_tokens": 5, "output_tokens": 2, "total_tokens": 7}}).to_string())
        }
    })
    .await;
    let svc = service(OpenAiCompatProvider::new(openai(
        &server.base,
        "openai/gpt-5.5",
    )));
    let step = svc.run_agent_step(&request(first_turn())).await.unwrap();
    assert_eq!(
        calls_of(&step.step),
        vec![("search_memory".to_string(), json!({"query": "kiln"}))]
    );
    let first = server.seen()[0].json();
    assert_eq!(server.seen()[0].path, "/v1/responses");
    assert_eq!(first["tools"][0]["type"], "function");
    assert_eq!(first["tools"][0]["name"], "search_memory");
    assert_eq!(first["tools"][1]["name"], "mcp__deep_wiki__ask");

    let mut messages = first_turn();
    messages.push(msg("assistant", &step.raw));
    messages.push(msg(
        "user",
        &format!("TOOL_RESULTS_DATA: {}", json!([{"result": {"id": "M1"}}])),
    ));
    let answer = svc.run_agent_step(&request(messages)).await.unwrap();
    assert!(matches!(answer.step, AgentStep::Answer { .. }));
    let input = server.seen()[1].json()["input"]
        .as_array()
        .cloned()
        .unwrap();
    let call = input.iter().find(|i| i["type"] == "function_call").unwrap();
    let output = input
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    assert_eq!(call["name"], "search_memory");
    assert_eq!(call["call_id"], output["call_id"]);
    assert!(output["output"].as_str().unwrap().contains("M1"));
}

/// Claude thinking with tools must be given its signed thinking back with
/// its tool uses, or Bedrock refuses the next call.
#[tokio::test]
async fn bedrock_gets_tool_config_and_claudes_signed_thinking_back() {
    let server = FakeHttp::start(|r| {
        let body = r.json();
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        if messages.len() > 1 {
            (200, json!({"output": {"message": {"role": "assistant", "content": [{"text": "Done [M1]."}]}},
                "stopReason": "end_turn", "usage": {"inputTokens": 5, "outputTokens": 2, "totalTokens": 7}}).to_string())
        } else {
            (200, json!({"output": {"message": {"role": "assistant", "content": [
                {"reasoningContent": {"reasoningText": {"text": "Memory first.", "signature": "c2lnbmVk"}}},
                {"toolUse": {"toolUseId": "tooluse_1", "name": "search_memory", "input": {"query": "kiln"}}}]}},
                "stopReason": "tool_use", "usage": {"inputTokens": 5, "outputTokens": 2, "totalTokens": 7}}).to_string())
        }
    })
    .await;
    let svc = service(BedrockProvider::new(bedrock(
        &server.base,
        "us.anthropic.claude-opus-5-5",
    )));
    let step = svc.run_agent_step(&request(first_turn())).await.unwrap();
    assert_eq!(
        calls_of(&step.step),
        vec![("search_memory".to_string(), json!({"query": "kiln"}))]
    );
    let first = server.seen()[0].json();
    let specs = first["toolConfig"]["tools"].as_array().unwrap();
    assert_eq!(specs[0]["toolSpec"]["name"], "search_memory");
    assert_eq!(
        specs[0]["toolSpec"]["inputSchema"]["json"]["type"],
        "object"
    );
    assert_eq!(specs[1]["toolSpec"]["name"], "mcp__deep_wiki__ask");
    let system = first["system"][0]["text"].as_str().unwrap();
    assert!(!system.contains("search_memory {"), "{system}");

    let mut messages = first_turn();
    messages.push(msg("assistant", &step.raw));
    messages.push(msg(
        "user",
        &format!("TOOL_RESULTS_DATA: {}", json!([{"result": {"id": "M1"}}])),
    ));
    messages.push(msg("user", "NOTICE: answer now."));
    svc.run_agent_step(&request(messages)).await.unwrap();
    let second = server.seen()[1].json();
    let sent = second["messages"].as_array().unwrap();
    assert_eq!(sent.len(), 3, "{sent:?}");
    let used = sent[1]["content"].as_array().unwrap();
    assert_eq!(
        used[0],
        json!({"reasoningContent": {"reasoningText": {"text": "Memory first.", "signature": "c2lnbmVk"}}}),
        "the signed thinking leads the tool use"
    );
    let id = used[1]["toolUse"]["toolUseId"].as_str().unwrap();
    assert_eq!(used[1]["toolUse"]["name"], "search_memory");
    assert_eq!(used[1]["toolUse"]["input"], json!({"query": "kiln"}));
    let results = sent[2]["content"].as_array().unwrap();
    assert_eq!(results[0]["toolResult"]["toolUseId"], id);
    assert!(results[0]["toolResult"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("M1"));
    assert_eq!(
        results[1]["text"], "NOTICE: answer now.",
        "text after the results"
    );
    assert!(
        second["toolConfig"].is_object(),
        "required with toolUse blocks"
    );
}

#[tokio::test]
async fn bedrock_streams_tool_use_and_signed_thinking() {
    use aws_frames::event;
    let server = FakeHttp::start_bytes(|_| {
        let mut out = Vec::new();
        for (kind, payload) in [
            ("messageStart", json!({"role": "assistant"})),
            ("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "Check memory."}}})),
            ("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"signature": "c2ln"}}})),
            ("contentBlockStop", json!({"contentBlockIndex": 0})),
            ("contentBlockStart", json!({"contentBlockIndex": 1, "start": {"toolUse": {"toolUseId": "tooluse_9", "name": "mcp__deep_wiki__ask"}}})),
            ("contentBlockDelta", json!({"contentBlockIndex": 1, "delta": {"toolUse": {"input": "{\"question\":"}}})),
            ("contentBlockDelta", json!({"contentBlockIndex": 1, "delta": {"toolUse": {"input": "\"jwt?\"}"}}})),
            ("contentBlockStop", json!({"contentBlockIndex": 1})),
            ("messageStop", json!({"stopReason": "tool_use"})),
            ("metadata", json!({"usage": {"inputTokens": 5, "outputTokens": 3, "totalTokens": 8}})),
        ] {
            out.extend(event(kind, payload));
        }
        (200, out)
    })
    .await;
    let svc = service(BedrockProvider::new(bedrock(
        &server.base,
        "us.anthropic.claude-opus-5-5",
    )));
    let thought = Arc::new(Mutex::new(String::new()));
    let seen = thought.clone();
    let sink: StreamSink = Arc::new(move |e| {
        if let korestra_model::StreamEvent::Reasoning(r) = e {
            seen.lock().unwrap().push_str(&r);
        }
    });
    let step = svc
        .run_agent_step_streaming(&request(first_turn()), sink)
        .await
        .unwrap();
    assert_eq!(
        calls_of(&step.step),
        vec![(
            "mcp__deep.wiki__ask".to_string(),
            json!({"question": "jwt?"})
        )]
    );
    assert_eq!(*thought.lock().unwrap(), "Check memory.");
    let raw: Value = serde_json::from_str(&step.raw).unwrap();
    assert_eq!(
        raw["replay"]["bedrock"][0],
        json!({"reasoningContent": {"reasoningText": {"text": "Check memory.", "signature": "c2ln"}}})
    );
    assert!(server.seen()[0].path.ends_with("/converse-stream"));
}

#[tokio::test]
async fn up_to_twenty_calls_a_step_and_no_more() {
    let calls: Vec<Value> = (0..25)
        .map(|i| json!({"tool": "search_memory", "args": {"query": format!("q{i}")}}))
        .collect();
    let svc = ModelService::with_fixture_output(
        json!({"type": "tool_calls", "calls": calls}).to_string(),
    );
    let step = svc.run_agent_step(&request(first_turn())).await.unwrap();
    let got = calls_of(&step.step);
    assert_eq!(got.len(), 20);
    assert_eq!(korestra_model::MAX_TOOL_CALLS_PER_STEP, 20);
    // What is kept names the 20 that run.
    let raw: Value = serde_json::from_str(&step.raw).unwrap();
    assert_eq!(raw["calls"].as_array().unwrap().len(), 20);
    let project = svc
        .run_project_agent_step(&request(first_turn()))
        .await
        .unwrap();
    assert_eq!(calls_of(&project.step).len(), 20);
    let custom = svc
        .run_custom_agent_step(&request(first_turn()), None)
        .await
        .unwrap();
    assert_eq!(calls_of(&custom.step).len(), 20);
}

fn signed_tool_call(tool: &str, query: &str, thinking: &str, sig: &str) -> String {
    json!({
        "type": "tool_calls",
        "calls": [{"tool": tool, "args": {"query": query}}],
        "replay": {
            "bedrock": [{
                "reasoningContent": {
                    "reasoningText": {"text": thinking, "signature": sig}
                }
            }]
        }
    })
    .to_string()
}

/// A follow-up turn replaying an earlier turn's signed thinking block after
/// `system`, `tools`, or history changed: Bedrock Opus 5.6 returns 400
/// `bound to a different conversation`. Korestra strips the stale prior-turn
/// thinking block (without touching the current turn's own thinking on later
/// calls) and keeps native tools enabled even when the error mentions `tools`.
#[tokio::test]
async fn bedrock_recovers_from_stale_prior_turn_thinking_block_on_followup() {
    let server = FakeHttp::start(|r| {
        let body = r.json();
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        // Prior turn's second assistant call is at messages[3].
        let stale_present = messages
            .get(3)
            .and_then(|m| m["content"].as_array())
            .is_some_and(|c| c.iter().any(|b| b.get("reasoningContent").is_some()));
        if stale_present {
            return (
                400,
                json!({
                    "message": "The model returned the following errors: messages.3.content.0: \
                                Invalid `signature` in `thinking` block. The block is bound to a \
                                different conversation. Remove the block, or set \
                                `thinking.block_binding.prefix_mismatch_behavior` to \
                                \"drop_block\". That setting requires the \
                                `thinking-binding-controls-2026-08-01` value in the \
                                `anthropic-beta` header. The `tools` list differs from the one \
                                this block was created with."
                })
                .to_string(),
            );
        }
        if messages.len() == 7 {
            // Follow-up call 1: return a new tool call with fresh signed thinking.
            (
                200,
                json!({
                    "output": {"message": {"role": "assistant", "content": [
                        {"reasoningContent": {"reasoningText": {"text": "Fresh turn thought.", "signature": "sig_new"}}},
                        {"toolUse": {"toolUseId": "tooluse_new", "name": "search_memory", "input": {"query": "followup"}}}
                    ]}},
                    "stopReason": "tool_use",
                    "usage": {"inputTokens": 10, "outputTokens": 4, "totalTokens": 14}
                })
                .to_string(),
            )
        } else {
            // Follow-up call 2: current turn's thinking must still be present.
            (
                200,
                json!({
                    "output": {"message": {"role": "assistant", "content": [{"text": "Follow-up answer [M1]."}]}},
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 12, "outputTokens": 5, "totalTokens": 17}
                })
                .to_string(),
            )
        }
    })
    .await;

    let provider = BedrockProvider::new(bedrock(&server.base, "us.anthropic.claude-opus-5-6"))
        .with_options(korestra_model::ProviderOptions {
            effort: Some(korestra_model::Effort::High),
            ..Default::default()
        });
    let svc = service(provider);

    // Prior completed turn with two tool calls, then a follow-up question.
    let mut convo = vec![
        msg("system", "Use memory."),
        msg("user", "First question"),
        msg(
            "assistant",
            &signed_tool_call("search_memory", "a", "Thought 1", "sig1"),
        ),
        msg(
            "user",
            &format!("TOOL_RESULTS_DATA: {}", json!([{"result": {"id": "M1"}}])),
        ),
        msg(
            "assistant",
            &signed_tool_call("search_memory", "b", "Thought 2", "sig2"),
        ),
        msg(
            "user",
            &format!("TOOL_RESULTS_DATA: {}", json!([{"result": {"id": "M2"}}])),
        ),
        msg("assistant", "First answer [M1]."),
        msg("user", "Follow-up question"),
    ];

    let step1 = svc.run_agent_step(&request(convo.clone())).await.unwrap();
    assert_eq!(
        calls_of(&step1.step),
        vec![("search_memory".to_string(), json!({"query": "followup"}))]
    );
    // Attempt 1 failed 400; attempt 2 stripped prior thinking and succeeded.
    let seen = server.seen();
    assert_eq!(seen.len(), 2, "retried once after 400");
    let retry_msgs = seen[1].json()["messages"].as_array().cloned().unwrap();
    assert!(
        retry_msgs[1]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b.get("reasoningContent").is_none()),
        "prior turn 1 thinking stripped"
    );
    assert!(
        retry_msgs[3]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b.get("reasoningContent").is_none()),
        "prior turn 2 thinking stripped"
    );
    assert!(
        seen[1].json()["toolConfig"].is_object(),
        "native tools must not be disabled when the prefix-mismatch message mentions tools"
    );

    // Call 2 of the same follow-up turn remembers to omit prior thinking and
    // preserves the current turn's fresh signed thinking with no extra 400.
    convo.push(msg("assistant", &step1.raw));
    convo.push(msg(
        "user",
        &format!("TOOL_RESULTS_DATA: {}", json!([{"result": {"id": "M1"}}])),
    ));
    let step2 = svc.run_agent_step(&request(convo)).await.unwrap();
    assert!(matches!(step2.step, AgentStep::Answer { .. }));
    let seen = server.seen();
    assert_eq!(seen.len(), 3, "no wasted 400 on call 2 of the same turn");
    let call2_msgs = seen[2].json()["messages"].as_array().cloned().unwrap();
    assert!(
        call2_msgs[3]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b.get("reasoningContent").is_none()),
        "prior turn thinking stays stripped"
    );
    assert_eq!(
        call2_msgs[7]["content"][0],
        json!({"reasoningContent": {"reasoningText": {"text": "Fresh turn thought.", "signature": "sig_new"}}}),
        "current turn's own thinking is preserved"
    );
}

/// When a prefix mismatch hits a thinking block inside the current turn (for
/// example after in-turn compaction), Bedrock is asked again with
/// `thinking.block_binding.prefix_mismatch_behavior = "drop_block"` and the
/// `thinking-binding-controls-2026-08-01` beta — even when no explicit effort
/// was configured.
#[tokio::test]
async fn bedrock_retries_current_turn_prefix_mismatch_with_drop_block_beta() {
    let server = FakeHttp::start(|r| {
        let body = r.json();
        let fields = &body["additionalModelRequestFields"];
        let has_drop =
            fields["thinking"]["block_binding"]["prefix_mismatch_behavior"] == "drop_block";
        let has_beta = fields["anthropic_beta"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "thinking-binding-controls-2026-08-01"));
        if has_drop && has_beta {
            (
                200,
                json!({
                    "output": {"message": {"role": "assistant", "content": [{"text": "Recovered [M1]."}]}},
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 8, "outputTokens": 3, "totalTokens": 11}
                })
                .to_string(),
            )
        } else {
            (
                400,
                json!({
                    "message": "The model returned the following errors: messages.1.content.0: \
                                Invalid `signature` in `thinking` block. The block is bound to a \
                                different conversation. Remove the block, or set \
                                `thinking.block_binding.prefix_mismatch_behavior` to \"drop_block\"."
                })
                .to_string(),
            )
        }
    })
    .await;

    // effort = None -> plan.fields starts as None; recovery must synthesize
    // `thinking: {type: "adaptive", block_binding: ...}` and `anthropic_beta`.
    let svc = service(BedrockProvider::new(bedrock(
        &server.base,
        "us.anthropic.claude-opus-5-6",
    )));
    let messages = vec![
        msg("system", "Use memory."),
        msg("user", "Current question"),
        msg(
            "assistant",
            &signed_tool_call("search_memory", "kiln", "Thought", "sig_cur"),
        ),
        msg(
            "user",
            &format!("TOOL_RESULTS_DATA: {}", json!([{"result": {"id": "M1"}}])),
        ),
    ];

    let step = svc
        .run_agent_step(&request(messages.clone()))
        .await
        .unwrap();
    assert!(matches!(step.step, AgentStep::Answer { .. }));
    let seen = server.seen();
    assert_eq!(seen.len(), 2);
    let fields = &seen[1].json()["additionalModelRequestFields"];
    assert_eq!(
        fields["thinking"],
        json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}})
    );
    assert_eq!(
        fields["anthropic_beta"],
        json!(["thinking-binding-controls-2026-08-01"])
    );

    // Subsequent call on the same provider remembers `drop_block` immediately.
    let step2 = svc.run_agent_step(&request(messages)).await.unwrap();
    assert!(matches!(step2.step, AgentStep::Answer { .. }));
    assert_eq!(server.seen().len(), 3, "no second 400 on the next call");
}

/// If a model rejects stripping prior-turn thinking with
/// `Expected thinking or redacted_thinking, but found tool_use`, Bedrock
/// restores the prior thinking blocks and retries with `drop_block`.
#[tokio::test]
async fn bedrock_falls_back_to_drop_block_when_prior_strip_is_refused() {
    let server = FakeHttp::start(|r| {
        let body = r.json();
        let fields = &body["additionalModelRequestFields"];
        let has_drop =
            fields["thinking"]["block_binding"]["prefix_mismatch_behavior"] == "drop_block";
        let has_beta = fields["anthropic_beta"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "thinking-binding-controls-2026-08-01"));
        let has_thinking = body["messages"][1]["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b.get("reasoningContent").is_some());
        if has_drop && has_beta && has_thinking {
            (
                200,
                json!({
                    "output": {"message": {"role": "assistant", "content": [{"text": "Recovered [M1]."}]}},
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 8, "outputTokens": 3, "totalTokens": 11}
                })
                .to_string(),
            )
        } else if !has_thinking {
            (
                400,
                json!({
                    "message": "messages.1.content.0.type: Expected `thinking` or \
                                `redacted_thinking`, but found `tool_use`."
                })
                .to_string(),
            )
        } else {
            (
                400,
                json!({
                    "message": "messages.1.content.0: Invalid `signature` in `thinking` block. \
                                The block is bound to a different conversation."
                })
                .to_string(),
            )
        }
    })
    .await;

    let svc = service(
        BedrockProvider::new(bedrock(&server.base, "us.anthropic.claude-opus-5-6")).with_options(
            korestra_model::ProviderOptions {
                effort: Some(korestra_model::Effort::High),
                ..Default::default()
            },
        ),
    );
    let convo = vec![
        msg("system", "Use memory."),
        msg("user", "First question"),
        msg(
            "assistant",
            &signed_tool_call("search_memory", "a", "Thought 1", "sig1"),
        ),
        msg(
            "user",
            &format!("TOOL_RESULTS_DATA: {}", json!([{"result": {"id": "M1"}}])),
        ),
        msg("assistant", "First answer [M1]."),
        msg("user", "Follow-up question"),
    ];

    let step = svc.run_agent_step(&request(convo)).await.unwrap();
    assert!(matches!(step.step, AgentStep::Answer { .. }));
    assert_eq!(
        server.seen().len(),
        3,
        "initial -> prior strip refused -> drop_block succeeds"
    );
}

/// If an endpoint refuses `block_binding` itself (for example GovCloud or an
/// older Claude model returning `Extra inputs are not permitted`), Bedrock
/// falls back to stripping replayed thinking blocks instead of failing.
#[tokio::test]
async fn bedrock_falls_back_to_stripping_thinking_when_block_binding_is_refused() {
    let server = FakeHttp::start(|r| {
        let body = r.json();
        let has_block_binding = body
            .pointer("/additionalModelRequestFields/thinking/block_binding")
            .is_some();
        let has_thinking = body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| {
                m["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|b| b.get("reasoningContent").is_some())
            });
        if has_block_binding {
            (
                400,
                json!({"message": "thinking.adaptive.block_binding: Extra inputs are not permitted"})
                    .to_string(),
            )
        } else if has_thinking {
            (
                400,
                json!({
                    "message": "messages.1.content.0: Invalid `signature` in `thinking` block. \
                                The block is bound to a different conversation."
                })
                .to_string(),
            )
        } else {
            (
                200,
                json!({
                    "output": {"message": {"role": "assistant", "content": [{"text": "Done [M1]."}]}},
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 5, "outputTokens": 2, "totalTokens": 7}
                })
                .to_string(),
            )
        }
    })
    .await;

    let svc = service(
        BedrockProvider::new(bedrock(&server.base, "us.anthropic.claude-opus-5-6")).with_options(
            korestra_model::ProviderOptions {
                effort: Some(korestra_model::Effort::Medium),
                ..Default::default()
            },
        ),
    );
    let messages = vec![
        msg("system", "Use memory."),
        msg("user", "Current question"),
        msg(
            "assistant",
            &signed_tool_call("search_memory", "kiln", "Thought", "sig_cur"),
        ),
        msg(
            "user",
            &format!("TOOL_RESULTS_DATA: {}", json!([{"result": {"id": "M1"}}])),
        ),
    ];

    let step = svc.run_agent_step(&request(messages)).await.unwrap();
    assert!(matches!(step.step, AgentStep::Answer { .. }));
    let seen = server.seen();
    assert_eq!(
        seen.len(),
        3,
        "initial -> drop_block refused -> stripped thinking"
    );
    assert!(seen[2].json()["additionalModelRequestFields"]["thinking"]
        .get("block_binding")
        .is_none());
    assert!(seen[2].json()["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .all(|b| b.get("reasoningContent").is_none()));
}

/// Thinking-block prefix-mismatch recovery does not depend on model names: an
/// opaque Bedrock application inference profile ARN (or any future model id)
/// recovers through `drop_block` + beta flag when Bedrock returns the error.
#[tokio::test]
async fn bedrock_recovers_thinking_binding_mismatch_for_opaque_profile_arn() {
    let server = FakeHttp::start(|r| {
        let body = r.json();
        let fields = &body["additionalModelRequestFields"];
        let has_drop =
            fields["thinking"]["block_binding"]["prefix_mismatch_behavior"] == "drop_block";
        let has_beta = fields["anthropic_beta"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "thinking-binding-controls-2026-08-01"));
        if has_drop && has_beta {
            (
                200,
                json!({
                    "output": {"message": {"role": "assistant", "content": [{"text": "Recovered [M1]."}]}},
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 6, "outputTokens": 2, "totalTokens": 8}
                })
                .to_string(),
            )
        } else {
            (
                400,
                json!({
                    "message": "The model returned the following errors: messages.1.content.0: \
                                Invalid `signature` in `thinking` block. The block is bound to a \
                                different conversation. Remove the block, or set \
                                `thinking.block_binding.prefix_mismatch_behavior` to \"drop_block\"."
                })
                .to_string(),
            )
        }
    })
    .await;

    let arn = "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/custom-profile";
    let svc = service(BedrockProvider::new(bedrock(&server.base, arn)));
    let messages = vec![
        msg("system", "Use memory."),
        msg("user", "Current question"),
        msg(
            "assistant",
            &signed_tool_call("search_memory", "kiln", "Thought", "sig_arn"),
        ),
        msg(
            "user",
            &format!("TOOL_RESULTS_DATA: {}", json!([{"result": {"id": "M1"}}])),
        ),
    ];

    let step = svc.run_agent_step(&request(messages)).await.unwrap();
    assert!(matches!(step.step, AgentStep::Answer { .. }));
    let seen = server.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[1].json()["additionalModelRequestFields"]["thinking"]["block_binding"]
            ["prefix_mismatch_behavior"],
        "drop_block"
    );
    assert_eq!(
        seen[1].json()["additionalModelRequestFields"]["anthropic_beta"],
        json!(["thinking-binding-controls-2026-08-01"])
    );
}
