// SPDX-License-Identifier: Apache-2.0
//! The models' own web search:
//! models use their built-in web search on Bedrock and on OpenAI-compatible
//! endpoints.
//!
//! Driven against a loopback replay of the documented shapes: OpenAI's
//! Responses API `web_search` tool (verified live on a gateway: a
//! `web_search_call` and `url_citation`s), a gateway
//! refusing `{"type": "web_search"}` on Chat Completions with the list of
//! the tool types it takes (verbatim), and AWS's "Web Search"
//! guide: GPT models on the `bedrock-mantle` endpoint's Responses API with
//! `{"type": "web_search", "external_web_access": false}`. No Bedrock key is
//! available here.

#[path = "support/fake_http.rs"]
mod fake_http;
use fake_http::FakeHttp;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use korestra_model::bedrock::{BedrockConfig, BedrockProvider};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{
    AgentMessage, CallOptions, Provider, ProviderOptions, StreamEvent, StreamSink, WebSearch,
};
use serde_json::{json, Value};

/// What a gateway said, verbatim, to `{"type": "web_search"}` on
/// Chat Completions.
const GATEWAY_TOOLS_400: &str = r#"{"error":{"message":"Invalid discriminator value. Expected 'function' | 'custom' | 'vercel:browserbase_fetch' | 'vercel:browserbase_search' | 'vercel:exa_search' | 'vercel:parallel_search' | 'vercel:perplexity_search' | 'vercel:tako_search'","type":"invalid_request_error","param":"tools.0.type","code":"invalid_request_error"}}"#;

fn msgs() -> Vec<AgentMessage> {
    vec![
        AgentMessage {
            parts: Vec::new(),
            role: "system".into(),
            content: "rules".into(),
        },
        AgentMessage {
            parts: Vec::new(),
            role: "user".into(),
            content: "What is the newest Rust release?".into(),
        },
    ]
}

fn web(tool: Option<&'static str>) -> ProviderOptions {
    ProviderOptions {
        effort: None,
        max_output_tokens: None,
        model_max_output: None,
        web_search: Some(WebSearch {
            tool,
            external_web_access: false,
        }),
        cache_ttl: Default::default(),
    }
}

const SEARCH: CallOptions = CallOptions {
    web_search: true,
    output_room: None,
    tools: None,
};
const NO_SEARCH: CallOptions = CallOptions {
    web_search: false,
    output_room: None,
    tools: None,
};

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

fn responses_ok(text: &str) -> String {
    json!({
        "id": "resp_1", "object": "response", "status": "completed",
        "output": [
            {"type": "web_search_call", "id": "ws_1", "status": "completed",
             "action": {"type": "search", "query": "rust release"}},
            {"type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": text, "annotations": [
                 {"type": "url_citation", "url": "https://blog.rust-lang.org/", "title": "Rust Blog",
                  "start_index": 0, "end_index": 4}]}]}
        ],
        "usage": {"input_tokens": 100, "output_tokens": 10, "total_tokens": 110}
    })
    .to_string()
}

fn chat_ok(text: &str) -> String {
    json!({"choices": [{"message": {"role": "assistant", "content": text}}],
           "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}})
    .to_string()
}

fn converse_ok(text: &str) -> String {
    json!({
        "output": {"message": {"role": "assistant", "content": [{"text": text}]}},
        "stopReason": "end_turn",
        "usage": {"inputTokens": 11, "outputTokens": 7, "totalTokens": 18}
    })
    .to_string()
}

fn tools_of(body: &Value) -> Value {
    body.get("tools").cloned().unwrap_or(Value::Null)
}

// ------------------------------------------------------- OpenAI-compatible

#[tokio::test]
async fn gpt_on_the_responses_api_is_given_openais_web_search_tool_only_when_the_call_allows() {
    let server = FakeHttp::start(|_| (200, responses_ok("1.98.1"))).await;
    let provider =
        OpenAiCompatProvider::new(openai(&server.base, "openai/gpt-5.5")).with_options(web(None));
    let reply = provider
        .complete_messages_with(msgs(), None, SEARCH)
        .await
        .unwrap();
    assert_eq!(reply.text, "1.98.1");
    provider
        .complete_messages_with(msgs(), None, NO_SEARCH)
        .await
        .unwrap();
    let seen = server.seen();
    assert_eq!(seen[0].path, "/v1/responses");
    assert_eq!(tools_of(&seen[0].json()), json!([{"type": "web_search"}]));
    assert_eq!(tools_of(&seen[1].json()), Value::Null, "not asked for");
}

#[tokio::test]
async fn chat_completions_find_the_gateways_own_search_tool_once_and_keep_it() {
    let server = FakeHttp::start(|r| {
        let tools = tools_of(&r.json());
        if tools == json!([{"type": "web_search"}]) {
            (400, GATEWAY_TOOLS_400.into())
        } else {
            (200, chat_ok("searched"))
        }
    })
    .await;
    // A gateway of its own: the choice is remembered per endpoint.
    let base = format!("{}/find-once", server.base);
    let provider = OpenAiCompatProvider::new(openai(&base, "deepseek/deepseek-v4.1-flash"))
        .with_options(web(None));
    let reply = provider
        .complete_messages_with(msgs(), None, SEARCH)
        .await
        .unwrap();
    assert_eq!(reply.text, "searched");
    let seen = server.seen();
    assert_eq!(tools_of(&seen[0].json()), json!([{"type": "web_search"}]));
    assert_eq!(
        tools_of(&seen[1].json()),
        json!([{"type": "vercel:parallel_search"}]),
        "one of the search tools the gateway named (not a fetch)"
    );
    // The next provider on the same endpoint asks with it at once.
    OpenAiCompatProvider::new(openai(&base, "deepseek/deepseek-v4.1-flash"))
        .with_options(web(None))
        .complete_messages_with(msgs(), None, SEARCH)
        .await
        .unwrap();
    assert_eq!(server.seen().len(), 3);
    assert_eq!(
        tools_of(&server.seen()[2].json()),
        json!([{"type": "vercel:parallel_search"}])
    );
}

#[tokio::test]
async fn a_tool_type_the_owner_named_is_sent_as_it_is() {
    let server = FakeHttp::start(|_| (200, chat_ok("ok"))).await;
    OpenAiCompatProvider::new(openai(&server.base, "deepseek/deepseek-v4.1-flash"))
        .with_options(web(Some("vercel:perplexity_search")))
        .complete_messages_with(msgs(), None, SEARCH)
        .await
        .unwrap();
    assert_eq!(
        tools_of(&server.seen()[0].json()),
        json!([{"type": "vercel:perplexity_search"}])
    );
}

#[tokio::test]
async fn an_endpoint_without_web_search_answers_without_it_and_is_not_asked_again() {
    let server = FakeHttp::start(|r| {
        if r.json().get("tools").is_some() {
            (
                400,
                r#"{"error":{"message":"tools are not supported by this model"}}"#.into(),
            )
        } else {
            (200, chat_ok("plain"))
        }
    })
    .await;
    let base = format!("{}/no-search", server.base);
    let provider = OpenAiCompatProvider::new(openai(&base, "some/model")).with_options(web(None));
    for _ in 0..2 {
        let reply = provider
            .complete_messages_with(msgs(), None, SEARCH)
            .await
            .unwrap();
        assert_eq!(reply.text, "plain");
    }
    let with_tools = server
        .seen()
        .iter()
        .filter(|r| r.json().get("tools").is_some())
        .count();
    assert_eq!(with_tools, 1, "refused once, then not asked again");
}

#[tokio::test]
async fn a_streamed_responses_search_is_shown_while_it_runs() {
    let events = [
        json!({"type": "response.web_search_call.in_progress", "item_id": "ws_1"}),
        json!({"type": "response.web_search_call.searching", "item_id": "ws_1"}),
        json!({"type": "response.web_search_call.completed", "item_id": "ws_1"}),
        json!({"type": "response.output_text.delta", "delta": "1.98.1"}),
        json!({"type": "response.completed", "response": {"status": "completed",
               "output": [], "usage": {"input_tokens": 5, "output_tokens": 2, "total_tokens": 7}}}),
    ];
    let sse: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    let server = FakeHttp::start(move |_| (200, sse.clone())).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink_seen = seen.clone();
    let sink: StreamSink = Arc::new(move |e: StreamEvent| sink_seen.lock().unwrap().push(e));
    let reply = OpenAiCompatProvider::new(openai(&server.base, "gpt-5.5"))
        .with_options(web(None))
        .complete_messages_with(msgs(), Some(sink), SEARCH)
        .await
        .unwrap();
    assert_eq!(reply.text, "1.98.1");
    let searching = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, StreamEvent::WebSearch))
        .count();
    assert_eq!(searching, 1, "said once per search");
}

// ---------------------------------------------------------------- Bedrock

#[tokio::test]
async fn bedrock_gpt_searches_through_the_mantle_responses_api_inside_the_aws_boundary() {
    let server = FakeHttp::start(|_| (200, responses_ok("1.98.1"))).await;
    let reply = BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-5.6-terra"))
        .with_options(web(None))
        .complete_messages_with(msgs(), None, SEARCH)
        .await
        .unwrap();
    assert_eq!(reply.text, "1.98.1");
    let seen = server.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/mantle/openai/v1/responses");
    let body = seen[0].json();
    assert_eq!(
        body["model"], "openai.gpt-5.6-terra",
        "mantle takes the model id"
    );
    assert_eq!(body["store"], false);
    assert_eq!(
        tools_of(&body),
        json!([{"type": "web_search", "external_web_access": false}])
    );
    assert_eq!(
        seen[0].header("authorization"),
        Some("Bearer bedrock-test-key")
    );
}

#[tokio::test]
async fn bedrock_gpt_without_search_on_this_call_stays_on_bedrock_runtime() {
    let server = FakeHttp::start(|_| (200, responses_ok("ok"))).await;
    BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-5.6-terra"))
        .with_options(web(None))
        .complete_messages_with(msgs(), None, NO_SEARCH)
        .await
        .unwrap();
    let seen = server.seen();
    assert_eq!(seen[0].path, "/runtime/openai/v1/responses");
    assert!(seen[0].json().get("tools").is_none());
}

#[tokio::test]
async fn claude_on_bedrock_gets_no_web_search_because_aws_offers_none() {
    let server = FakeHttp::start(|_| (200, converse_ok("hi"))).await;
    BedrockProvider::new(bedrock(&server.base, "us.anthropic.claude-sonnet-5"))
        .with_options(web(None))
        .complete_messages_with(msgs(), None, SEARCH)
        .await
        .unwrap();
    let seen = server.seen();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].path.starts_with("/runtime/model/"),
        "{}",
        seen[0].path
    );
    assert!(seen[0].json().get("tools").is_none());
    assert!(seen[0].json().get("toolConfig").is_none());
}

#[tokio::test]
async fn a_mantle_refusal_answers_through_bedrock_runtime_and_is_not_asked_again() {
    let server = FakeHttp::start(|r| {
        if r.path.starts_with("/mantle") {
            (
                403,
                r#"{"message":"not authorized to perform bedrock-websearch:InvokeSearch"}"#.into(),
            )
        } else {
            (200, responses_ok("from runtime"))
        }
    })
    .await;
    let provider =
        BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-5.5")).with_options(web(None));
    for _ in 0..2 {
        let reply = provider
            .complete_messages_with(msgs(), None, SEARCH)
            .await
            .unwrap();
        assert_eq!(reply.text, "from runtime");
    }
    let paths: Vec<String> = server.seen().iter().map(|r| r.path.clone()).collect();
    assert_eq!(
        paths,
        [
            "/mantle/openai/v1/responses",
            "/runtime/openai/v1/responses",
            "/runtime/openai/v1/responses"
        ]
    );
}
