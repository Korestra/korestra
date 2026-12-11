// SPDX-License-Identifier: Apache-2.0
//! OpenAI models, Claude behind OpenAI-compatible endpoints, and chat are
//! asked to cache.
//!
//! Driven against a loopback replay of the documented shapes: Bedrock's
//! Responses API (`/openai/v1/responses`, AWS "Prompt caching for faster model
//! inference" and "Responses API", 2026-09), OpenAI's Responses API and
//! prompt-caching guide, and the `cache_control` content parts that
//! OpenAI-compatible gateways take for Claude. A live call needs the owner's
//! keys.

#[path = "support/fake_http.rs"]
mod fake_http;
use fake_http::FakeHttp;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use korestra_model::bedrock::{BedrockConfig, BedrockProvider};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{AgentMessage, Effort, Provider, ProviderOptions, StreamEvent, StreamSink};
use serde_json::{json, Value};

fn msg(role: &str, content: &str) -> AgentMessage {
    AgentMessage {
        parts: Vec::new(),
        role: role.into(),
        content: content.into(),
    }
}

/// An agent loop's third call: rules, then alternating turns.
fn loop_messages() -> Vec<AgentMessage> {
    vec![
        msg("system", "rules"),
        msg("user", "u1"),
        msg("assistant", "a1"),
        msg("user", "u2"),
        msg("assistant", "a2"),
        msg("user", "u3"),
    ]
}

fn options(effort: Option<&str>) -> ProviderOptions {
    ProviderOptions {
        effort: effort.map(|e| e.parse::<Effort>().unwrap()),
        max_output_tokens: None,
        model_max_output: None,
        web_search: None,
        cache_ttl: Default::default(),
    }
}

fn bedrock(base: &str, model: &str) -> BedrockConfig {
    BedrockConfig {
        region: "us-east-1".into(),
        api_key: "bedrock-test-key".into(),
        model: model.into(),
        timeout: Duration::from_secs(5),
        runtime_endpoint: Some(base.into()),
        control_endpoint: Some(base.into()),
        mantle_endpoint: None,
    }
}

fn openai(base: &str, model: &str) -> OpenAiCompatConfig {
    OpenAiCompatConfig {
        base_url: format!("{base}/v1"),
        api_key: "k".into(),
        model: model.into(),
        timeout: Duration::from_secs(5),
    }
}

/// A Responses API answer as AWS and OpenAI document it.
fn responses_ok(text: &str) -> String {
    json!({
        "id": "resp_1", "object": "response", "status": "completed",
        "output": [
            {"type": "reasoning", "summary": []},
            {"type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": text}]}
        ],
        "usage": {
            "input_tokens": 2048, "output_tokens": 256, "total_tokens": 2304,
            "input_tokens_details": {"cached_tokens": 1920, "cache_write_tokens": 64}
        }
    })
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

fn chat_ok(text: &str) -> String {
    json!({"choices": [{"message": {"role": "assistant", "content": text}}],
           "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}})
    .to_string()
}

/// The Responses input a loop's third call should carry, marks included.
fn marked_loop_input() -> Value {
    let text = |t: &str| json!({"type": "input_text", "text": t});
    let marked = |t: &str| {
        json!({"type": "input_text", "text": t,
               "prompt_cache_breakpoint": {"mode": "explicit"}})
    };
    let said = |t: &str| {
        json!({"type": "message", "role": "assistant",
               "content": [{"type": "output_text", "text": t}]})
    };
    json!([
        {"type": "message", "role": "developer", "content": [marked("rules")]},
        {"type": "message", "role": "user", "content": [text("u1")]},
        said("a1"),
        {"type": "message", "role": "user", "content": [marked("u2")]},
        said("a2"),
        {"type": "message", "role": "user", "content": [marked("u3")]},
    ])
}

fn recording_sink() -> (StreamSink, Arc<Mutex<Vec<StreamEvent>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink_seen = seen.clone();
    let sink: StreamSink = Arc::new(move |e: StreamEvent| sink_seen.lock().unwrap().push(e));
    (sink, seen)
}

// ---------------------------------------------------------------- Bedrock

#[tokio::test]
async fn bedrock_gpt_6_answers_through_the_responses_api_with_cache_breakpoints_and_nothing_stored()
{
    let server = FakeHttp::start(|_| (200, responses_ok("hello"))).await;
    let provider = BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-6-sol"))
        .with_options(options(Some("xhigh")));
    let reply = provider
        .complete_messages(loop_messages())
        .await
        .expect("responses ok");
    assert_eq!(reply.text, "hello", "only output_text; reasoning never");
    assert_eq!(reply.total_tokens, Some(2304));
    assert_eq!(
        (
            reply.usage.input,
            reply.usage.cache_read,
            reply.usage.cache_write,
            reply.usage.output
        ),
        (2048, 1920, 64, 256)
    );

    let req = server.seen().remove(0);
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/openai/v1/responses");
    assert_eq!(req.header("authorization"), Some("Bearer bedrock-test-key"));
    let body = req.json();
    assert_eq!(body["model"], "us.openai.gpt-6-sol");
    assert_eq!(body["store"], false, "Bedrock keeps nothing: {body}");
    assert!(body.get("temperature").is_none(), "GPT refuses it: {body}");
    assert_eq!(body["reasoning"], json!({"effort": "xhigh"}));
    assert!(body["max_output_tokens"].as_u64().is_some(), "{body}");
    assert_eq!(body["prompt_cache_options"], json!({"mode": "explicit"}));
    assert!(
        body["prompt_cache_options"].get("ttl").is_none(),
        "no ttl: the default lifetime only"
    );
    assert_eq!(body["input"], marked_loop_input());

    // A one-shot prompt is never sent again: only the rules are marked.
    let server = FakeHttp::start(|_| (200, responses_ok("ok"))).await;
    BedrockProvider::new(bedrock(&server.base, "global.openai.gpt-5.6-luna"))
        .complete_messages(vec![msg("system", "rules"), msg("user", "evidence")])
        .await
        .unwrap();
    let body = server.seen().remove(0).json();
    assert_eq!(
        body["input"][0]["content"][0]["prompt_cache_breakpoint"],
        json!({"mode": "explicit"})
    );
    assert!(
        body["input"][1]["content"][0]
            .get("prompt_cache_breakpoint")
            .is_none(),
        "{body}"
    );
}

#[tokio::test]
async fn bedrock_gpt_5_5_caches_on_its_own_through_the_responses_api() {
    let server = FakeHttp::start(|_| (200, responses_ok("ok"))).await;
    BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-5.5"))
        .with_options(options(Some("high")))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    let req = server.seen().remove(0);
    assert_eq!(req.path, "/openai/v1/responses");
    let body = req.json();
    assert_eq!(body["store"], false);
    assert_eq!(body["reasoning"], json!({"effort": "high"}));
    assert!(body.get("prompt_cache_options").is_none(), "{body}");
    assert!(
        !body.to_string().contains("prompt_cache_breakpoint"),
        "{body}"
    );
}

#[tokio::test]
async fn bedrock_gpt_falls_back_to_converse_without_temperature_when_responses_is_refused() {
    let server = FakeHttp::start(|r| {
        if r.path.starts_with("/openai/") {
            (
                403,
                json!({"message": "User is not authorized to perform: bedrock:InvokeModel on resource: default project"})
                    .to_string(),
            )
        } else {
            (200, converse_ok("via converse"))
        }
    })
    .await;
    let provider = BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-6-sol"))
        .with_options(options(Some("high")));
    for _ in 0..2 {
        let reply = provider.complete_messages(loop_messages()).await.unwrap();
        assert_eq!(reply.text, "via converse");
    }
    let seen = server.seen();
    let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/openai/v1/responses",
            "/model/us.openai.gpt-6-sol/converse",
            "/model/us.openai.gpt-6-sol/converse"
        ],
        "refused once, then Converse only"
    );
    let body = seen[1].json();
    assert!(
        body.get("inferenceConfig")
            .is_none_or(|c| c.get("temperature").is_none()),
        "GPT-6 refuses temperature: {body}"
    );
    // The next run's provider remembers the refusal.
    BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-6-sol"))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    assert_eq!(server.seen()[3].path, "/model/us.openai.gpt-6-sol/converse");
    assert_eq!(
        body["additionalModelRequestFields"],
        json!({"reasoning": {"effort": "high"}})
    );
}

#[tokio::test]
async fn a_bedrock_refusal_of_breakpoints_is_retried_without_them_and_not_sent_again() {
    let server = FakeHttp::start(|r| {
        if r.body.contains("prompt_cache") {
            (
                400,
                json!({"message": "prompt_cache_breakpoint is not supported for this model."})
                    .to_string(),
            )
        } else {
            (200, responses_ok("ok"))
        }
    })
    .await;
    let provider = BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-6-luna"));
    for _ in 0..2 {
        provider.complete_messages(loop_messages()).await.unwrap();
    }
    let seen = server.seen();
    assert!(seen.iter().all(|r| r.path == "/openai/v1/responses"));
    let marked: Vec<bool> = seen
        .iter()
        .map(|r| r.body.contains("prompt_cache"))
        .collect();
    assert_eq!(marked, [true, false, false]);
}

/// Seen in use: "request refused (400): This model doesn't support the
/// temperature field. Remove temperature and try again."
#[tokio::test]
async fn a_bedrock_model_that_refuses_temperature_is_asked_again_without_it() {
    let server = FakeHttp::start(|r| {
        if r.body.contains("temperature") {
            (
                400,
                json!({"message": "This model doesn't support the temperature field. Remove temperature and try again."})
                    .to_string(),
            )
        } else {
            (200, converse_ok("ok"))
        }
    })
    .await;
    let provider = BedrockProvider::new(bedrock(&server.base, "deepseek.v3-v1:0"));
    for _ in 0..2 {
        assert_eq!(
            provider
                .complete_messages(loop_messages())
                .await
                .unwrap()
                .text,
            "ok"
        );
    }
    let sent: Vec<bool> = server
        .seen()
        .iter()
        .map(|r| r.body.contains("temperature"))
        .collect();
    assert_eq!(sent, [true, false, false]);
}

// ------------------------------------------------------ OpenAI-compatible

#[tokio::test]
async fn openai_compatible_claude_marks_the_rules_and_the_last_two_user_turns() {
    let server = FakeHttp::start(|_| (200, chat_ok("ok"))).await;
    let provider = OpenAiCompatProvider::new(openai(&server.base, "anthropic/claude-sonnet-5"));
    provider.complete_messages(loop_messages()).await.unwrap();
    // Claude Sonnet 5 offers the one-hour cache: the default.
    let marked = |t: &str| {
        json!([{"type": "text", "text": t,
                "cache_control": {"type": "ephemeral", "ttl": "1h"}}])
    };
    let body = server.seen().remove(0).json();
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": marked("rules")},
            {"role": "user", "content": "u1"},
            {"role": "assistant", "content": "a1"},
            {"role": "user", "content": marked("u2")},
            {"role": "assistant", "content": "a2"},
            {"role": "user", "content": marked("u3")},
        ]),
        "the older mark is where the previous call wrote; one hour (LLM_CACHE_TTL)"
    );

    // The project agent's shape: tool results then a notice, both user
    // messages — the mark ends each run of user messages.
    let server = FakeHttp::start(|_| (200, chat_ok("ok"))).await;
    OpenAiCompatProvider::new(openai(&server.base, "claude-opus-5-5"))
        .complete_messages(vec![
            msg("system", "rules"),
            msg("user", "u1"),
            msg("assistant", "a1"),
            msg("user", "results"),
            msg("user", "notice"),
        ])
        .await
        .unwrap();
    let body = server.seen().remove(0).json();
    let is_marked = |i: usize| body["messages"][i]["content"].is_array();
    assert_eq!(
        (0..5).map(is_marked).collect::<Vec<_>>(),
        [true, true, false, false, true],
        "{body}"
    );

    // A chat turn streams, and carries the same marks.
    let server = FakeHttp::start(|_| (200, chat_ok("streamed"))).await;
    let (sink, _) = recording_sink();
    OpenAiCompatProvider::new(openai(&server.base, "anthropic/claude-sonnet-5"))
        .complete_messages_streaming(loop_messages(), sink)
        .await
        .unwrap();
    let body = server.seen().remove(0).json();
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"][5]["content"], marked("u3"));

    // One prompt, never sent again: nothing marked. Other models: never.
    for (model, messages) in [
        ("anthropic/claude-sonnet-5", vec![msg("user", "one prompt")]),
        ("deepseek/deepseek-v4.1-flash", loop_messages()),
    ] {
        let server = FakeHttp::start(|_| (200, chat_ok("ok"))).await;
        OpenAiCompatProvider::new(openai(&server.base, model))
            .complete_messages(messages)
            .await
            .unwrap();
        let body = server.seen().remove(0).body;
        assert!(!body.contains("cache_control"), "{model}: {body}");
    }
}

#[tokio::test]
async fn an_endpoint_that_refuses_cache_control_is_asked_again_without_it() {
    let server = FakeHttp::start(|r| {
        if r.body.contains("cache_control") {
            (
                400,
                json!({"error": {"message": "messages[0].content: expected a string"}}).to_string(),
            )
        } else {
            (200, chat_ok("ok"))
        }
    })
    .await;
    let provider = OpenAiCompatProvider::new(openai(&server.base, "claude-sonnet-5"))
        .with_options(options(Some("high")));
    for _ in 0..2 {
        provider.complete_messages(loop_messages()).await.unwrap();
    }
    let seen = server.seen();
    let marked: Vec<bool> = seen
        .iter()
        .map(|r| r.body.contains("cache_control"))
        .collect();
    assert_eq!(marked, [true, false, false]);
    assert!(
        seen.iter().all(|r| r.json()["reasoning_effort"] == "high"),
        "only the cache marks were dropped"
    );
}

#[tokio::test]
async fn openai_compatible_gpt_6_uses_the_responses_api_with_breakpoints_and_nothing_stored() {
    let server = FakeHttp::start(|_| (200, responses_ok("hi"))).await;
    let provider = OpenAiCompatProvider::new(openai(&server.base, "gpt-6-sol"))
        .with_options(options(Some("high")));
    let reply = provider.complete_messages(loop_messages()).await.unwrap();
    assert_eq!(reply.text, "hi");
    assert_eq!(
        (reply.usage.cache_read, reply.usage.cache_write),
        (1920, 64)
    );
    let req = server.seen().remove(0);
    assert_eq!(req.path, "/v1/responses");
    assert_eq!(req.header("authorization"), Some("Bearer k"));
    let body = req.json();
    assert_eq!(body["model"], "gpt-6-sol");
    assert_eq!(body["store"], false);
    assert!(body.get("temperature").is_none(), "{body}");
    assert_eq!(body["reasoning"], json!({"effort": "high"}));
    assert_eq!(body["prompt_cache_options"], json!({"mode": "explicit"}));
    assert!(body.get("prompt_cache_key").is_none(), "{body}");
    assert_eq!(body["input"], marked_loop_input());
}

#[tokio::test]
async fn openai_compatible_gpt_5_5_carries_a_stable_cache_key_and_no_breakpoints() {
    let server = FakeHttp::start(|_| (200, responses_ok("ok"))).await;
    let provider = OpenAiCompatProvider::new(openai(&server.base, "openai/gpt-5.5"));
    provider.complete_messages(loop_messages()).await.unwrap();
    let mut longer = loop_messages();
    longer.push(msg("assistant", "a3"));
    longer.push(msg("user", "u4"));
    provider.complete_messages(longer).await.unwrap();
    provider
        .complete_messages(vec![msg("system", "other rules"), msg("user", "q")])
        .await
        .unwrap();
    let keys: Vec<String> = server
        .seen()
        .iter()
        .map(|r| {
            let body = r.json();
            assert_eq!(r.path, "/v1/responses");
            assert!(body.get("prompt_cache_options").is_none(), "{body}");
            assert!(!r.body.contains("prompt_cache_breakpoint"), "{body}");
            body["prompt_cache_key"].as_str().unwrap_or("").to_string()
        })
        .collect();
    assert!(keys[0].starts_with("korestra-"), "{keys:?}");
    assert!(!keys[0].contains("rules"), "a hash, not the text");
    assert_eq!(keys[0], keys[1], "same rules, same key");
    assert_ne!(keys[0], keys[2], "other rules, other key");
}

#[tokio::test]
async fn an_endpoint_without_the_responses_api_falls_back_to_chat_completions_once() {
    let server = FakeHttp::start(|r| {
        if r.path.ends_with("/responses") {
            (404, "404 page not found".into())
        } else {
            (200, chat_ok("from chat"))
        }
    })
    .await;
    let provider = OpenAiCompatProvider::new(openai(&server.base, "gpt-5.5"));
    for _ in 0..2 {
        assert_eq!(
            provider
                .complete_messages(loop_messages())
                .await
                .unwrap()
                .text,
            "from chat"
        );
    }
    let seen = server.seen();
    let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/v1/responses",
            "/v1/chat/completions",
            "/v1/chat/completions"
        ]
    );
    let body = seen[1].json();
    assert!(body.get("temperature").is_none(), "GPT refuses it: {body}");

    // A provider is built per agent run and chat turn: the next one
    // remembers, and does not ask for the Responses API again.
    OpenAiCompatProvider::new(openai(&server.base, "gpt-5.5"))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    assert_eq!(server.seen()[3].path, "/v1/chat/completions");

    // An endpoint that answers an unknown route with 400 is not asked again
    // and again with less: it falls back at once.
    let server = FakeHttp::start(|r| {
        if r.path.ends_with("/responses") {
            (
                400,
                json!({"error": {"message": "Invalid URL (POST /v1/responses)"}}).to_string(),
            )
        } else {
            (200, chat_ok("from chat"))
        }
    })
    .await;
    OpenAiCompatProvider::new(openai(&server.base, "gpt-6-sol"))
        .with_options(options(Some("high")))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    let paths: Vec<String> = server.seen().iter().map(|r| r.path.clone()).collect();
    assert_eq!(paths, ["/v1/responses", "/v1/chat/completions"]);
    assert!(
        body["prompt_cache_key"]
            .as_str()
            .is_some_and(|k| k.starts_with("korestra-")),
        "{body}"
    );
}

/// Chat streams GPT's reply as Responses events.
#[tokio::test]
async fn a_chat_turn_with_gpt_streams_through_the_responses_api() {
    let completed = json!({
        "type": "response.completed",
        "response": {"status": "completed", "output": [
            {"type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": "Hello [M1]."}]}],
            "usage": {"input_tokens": 3000, "output_tokens": 9, "total_tokens": 3009,
                      "input_tokens_details": {"cached_tokens": 2944, "cache_write_tokens": 0}}}
    });
    let sse = format!(
        "event: response.created\ndata: {}\n\n\
         event: response.reasoning_summary_text.delta\ndata: {}\n\n\
         event: response.output_text.delta\ndata: {}\n\n\
         event: response.output_text.delta\ndata: {}\n\n\
         event: response.completed\ndata: {}\n\n",
        json!({"type": "response.created", "response": {"id": "r"}}),
        json!({"type": "response.reasoning_summary_text.delta", "delta": "thinking"}),
        json!({"type": "response.output_text.delta", "delta": "Hel"}),
        json!({"type": "response.output_text.delta", "delta": "lo [M1]."}),
        completed,
    );
    let server = FakeHttp::start(move |_| (200, sse.clone())).await;
    let (sink, seen) = recording_sink();
    let reply = OpenAiCompatProvider::new(openai(&server.base, "openai/gpt-6-luna"))
        .complete_messages_streaming(loop_messages(), sink)
        .await
        .unwrap();
    assert_eq!(reply.text, "Hello [M1].");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            StreamEvent::Reasoning("thinking".into()),
            StreamEvent::Text("Hel".into()),
            StreamEvent::Text("lo [M1].".into()),
        ]
    );
    assert_eq!((reply.usage.input, reply.usage.cache_read), (3000, 2944));
    let req = server.seen().remove(0);
    assert_eq!(req.path, "/v1/responses");
    let body = req.json();
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["input"], marked_loop_input());
}

#[tokio::test]
async fn an_openai_compatible_model_that_refuses_temperature_is_asked_again_without_it() {
    let server = FakeHttp::start(|r| {
        if r.body.contains("temperature") {
            (
                400,
                json!({"error": {"message": "Unsupported value: 'temperature' does not support 0.0 with this model. Only the default (1) value is supported."}})
                    .to_string(),
            )
        } else {
            (200, chat_ok("ok"))
        }
    })
    .await;
    let provider = OpenAiCompatProvider::new(openai(&server.base, "glm-test"));
    for _ in 0..2 {
        provider.complete("q".into()).await.unwrap();
    }
    let sent: Vec<bool> = server
        .seen()
        .iter()
        .map(|r| r.body.contains("temperature"))
        .collect();
    assert_eq!(sent, [true, false, false]);
}
