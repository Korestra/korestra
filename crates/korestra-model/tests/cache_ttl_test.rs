// SPDX-License-Identifier: Apache-2.0
//! The one-hour prompt cache by default:
//! Claude 4.5 onward is asked for `ttl: "1h"` on Bedrock
//! (`cachePoint`) and behind OpenAI-compatible gateways (`cache_control`);
//! older Claude and every other model keep what their provider offers; a
//! refused `ttl` is dropped; one-hour writes are counted and priced apart.
//!
//! Driven against a loopback replay of AWS's documented Converse shapes
//! ("Prompt caching for faster model inference", `TokenUsage.cacheDetails`)
//! and the gateways' `cache_control` parts.

#[path = "support/fake_http.rs"]
mod fake_http;
use fake_http::FakeHttp;

use std::time::Duration;

use korestra_model::bedrock::{BedrockConfig, BedrockProvider};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{AgentMessage, CacheTtl, ModelPrices, Provider, ProviderOptions, TokenUsage};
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

fn converse_ok(usage: Value) -> String {
    json!({
        "output": {"message": {"role": "assistant", "content": [{"text": "ok"}]}},
        "stopReason": "end_turn",
        "usage": usage,
    })
    .to_string()
}

fn chat_ok() -> String {
    json!({"choices": [{"message": {"role": "assistant", "content": "ok"}}],
           "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}})
    .to_string()
}

fn five_minutes() -> ProviderOptions {
    ProviderOptions {
        cache_ttl: CacheTtl::FiveMinutes,
        ..Default::default()
    }
}

async fn bedrock_body(model: &str, options: ProviderOptions) -> Value {
    let usage = json!({"inputTokens": 1, "outputTokens": 1, "totalTokens": 2});
    let server = FakeHttp::start(move |_| (200, converse_ok(usage.clone()))).await;
    BedrockProvider::new(bedrock(&server.base, model))
        .with_options(options)
        .complete_messages(loop_messages())
        .await
        .expect("converse ok");
    server.seen().remove(0).json()
}

fn points(body: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let mut walk = vec![body.clone()];
    while let Some(v) = walk.pop() {
        match v {
            Value::Object(map) => {
                if let Some(p) = map.get("cachePoint") {
                    out.push(p.clone());
                }
                walk.extend(map.into_iter().map(|(_, v)| v));
            }
            Value::Array(items) => walk.extend(items),
            _ => {}
        }
    }
    out
}

#[tokio::test]
async fn bedrock_claude_from_4_5_caches_for_an_hour_by_default() {
    let hour = json!({"type": "default", "ttl": "1h"});
    for model in [
        "us.anthropic.claude-sonnet-4-6",
        "anthropic.claude-opus-5",
        "anthropic.claude-haiku-4-5-20251001-v1:0",
        "global.anthropic.claude-opus-4-5-20251101-v1:0",
        "anthropic.claude-fable-5-1",
        "anthropic.claude-opus-5-5",
    ] {
        let body = bedrock_body(model, ProviderOptions::default()).await;
        let marks = points(&body);
        assert_eq!(marks.len(), 3, "{model}: rules + the last two user turns");
        assert!(marks.iter().all(|p| *p == hour), "{model}: {body}");
    }
    // Five minutes only (AWS's table): no ttl, which may be refused there.
    for model in [
        "anthropic.claude-3-7-sonnet-20250219-v1:0",
        "anthropic.claude-sonnet-4-20250514-v1:0",
        "anthropic.claude-opus-4-1-20250805-v1:0",
        "us.anthropic.claude-opus-4-20250514-v1:0",
    ] {
        let body = bedrock_body(model, ProviderOptions::default()).await;
        let marks = points(&body);
        assert!(!marks.is_empty(), "{model} still caches: {body}");
        assert!(
            marks.iter().all(|p| *p == json!({"type": "default"})),
            "{model}: {body}"
        );
    }
    // `LLM_CACHE_TTL=5m`: the 5-minute cache everywhere.
    let body = bedrock_body("anthropic.claude-opus-5", five_minutes()).await;
    assert!(points(&body)
        .iter()
        .all(|p| *p == json!({"type": "default"})));
}

#[tokio::test]
async fn a_bedrock_refusal_of_the_ttl_keeps_the_cache_and_drops_the_ttl_for_good() {
    let server = FakeHttp::start(|req| {
        if req.body.contains("\"ttl\"") {
            (
                400,
                json!({"message": "ValidationException: cachePoint.ttl is not supported for this model"})
                    .to_string(),
            )
        } else {
            (
                200,
                converse_ok(json!({"inputTokens": 1, "outputTokens": 1, "totalTokens": 2})),
            )
        }
    })
    .await;
    let provider = BedrockProvider::new(bedrock(&server.base, "anthropic.claude-sonnet-4-5"));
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
    let seen = server.seen();
    let ttl: Vec<bool> = seen.iter().map(|r| r.body.contains("\"ttl\"")).collect();
    assert_eq!(ttl, [true, false, false]);
    assert!(
        seen.iter().all(|r| r.body.contains("cachePoint")),
        "only the ttl was dropped"
    );
}

#[tokio::test]
async fn bedrock_one_hour_writes_are_counted_from_cache_details_or_from_what_was_asked() {
    // AWS: `cacheDetails` breaks writes down by ttl, 1h before 5m.
    let usage = json!({
        "inputTokens": 100, "outputTokens": 10, "totalTokens": 3110,
        "cacheReadInputTokens": 1000, "cacheWriteInputTokens": 2000,
        "cacheDetails": [{"ttl": "1h", "inputTokens": 1500}, {"ttl": "5m", "inputTokens": 500}],
    });
    let server = FakeHttp::start(move |_| (200, converse_ok(usage.clone()))).await;
    let reply = BedrockProvider::new(bedrock(&server.base, "anthropic.claude-opus-5"))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    assert_eq!(reply.usage.cache_write, 2000);
    assert_eq!(reply.usage.cache_write_1h, 1500);

    // No breakdown: a call whose marks were all one-hour wrote one-hour.
    let usage = json!({"inputTokens": 100, "outputTokens": 10, "totalTokens": 2110,
                       "cacheWriteInputTokens": 2000});
    let plain = usage.clone();
    let server = FakeHttp::start(move |_| (200, converse_ok(usage.clone()))).await;
    let reply = BedrockProvider::new(bedrock(&server.base, "anthropic.claude-opus-5"))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    assert_eq!(reply.usage.cache_write_1h, 2000);
    // … and a 5-minute call none.
    let server = FakeHttp::start(move |_| (200, converse_ok(plain.clone()))).await;
    let reply = BedrockProvider::new(bedrock(&server.base, "anthropic.claude-opus-5"))
        .with_options(five_minutes())
        .complete_messages(loop_messages())
        .await
        .unwrap();
    assert_eq!(reply.usage.cache_write, 2000);
    assert_eq!(reply.usage.cache_write_1h, 0);
}

#[test]
fn one_hour_writes_are_priced_at_the_one_hour_price_else_twice_the_input() {
    let usage = TokenUsage {
        calls: 1,
        input: 4_000_000,
        cache_read: 1_000_000,
        cache_write: 2_000_000,
        cache_write_1h: 1_500_000,
        output: 1_000_000,
    };
    let prices = ModelPrices {
        input: Some(5.0),
        output: Some(25.0),
        cache_read: Some(0.5),
        cache_write: Some(6.25),
        cache_write_1h: Some(10.0),
    };
    // 1M uncached × 5 + 1M read × 0.5 + 0.5M 5-minute × 6.25 + 1.5M hour × 10 + 1M out × 25
    let expected = 5.0 + 0.5 + 3.125 + 15.0 + 25.0;
    assert!((prices.cost(&usage).unwrap() - expected).abs() < 1e-9);
    // No one-hour price anywhere: Anthropic's published rate, twice the input.
    let unpriced = ModelPrices {
        cache_write_1h: None,
        ..prices
    };
    let expected = 5.0 + 0.5 + 3.125 + 1.5 * 10.0 + 25.0;
    assert!((unpriced.cost(&usage).unwrap() - expected).abs() < 1e-9);
}

#[test]
fn the_setting_reads_an_hour_or_five_minutes() {
    for (text, ttl) in [
        ("1h", CacheTtl::OneHour),
        ("60m", CacheTtl::OneHour),
        (" 1H ", CacheTtl::OneHour),
        ("5m", CacheTtl::FiveMinutes),
        ("5 minutes", CacheTtl::FiveMinutes),
    ] {
        assert_eq!(text.parse::<CacheTtl>().unwrap(), ttl, "{text:?}");
    }
    assert!("2h".parse::<CacheTtl>().is_err());
    assert_eq!(CacheTtl::default(), CacheTtl::OneHour);
}

#[tokio::test]
async fn gateway_claude_is_marked_for_an_hour_and_a_refused_ttl_keeps_the_marks() {
    let hour = json!({"type": "ephemeral", "ttl": "1h"});
    let server = FakeHttp::start(|_| (200, chat_ok())).await;
    OpenAiCompatProvider::new(openai(&server.base, "anthropic/claude-sonnet-4.5"))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    let body = server.seen().remove(0).json();
    for i in [0, 3, 5] {
        assert_eq!(
            body["messages"][i]["content"][0]["cache_control"], hour,
            "{body}"
        );
    }
    // Claude 3.7 behind a gateway: the 5-minute mark, no ttl.
    let server = FakeHttp::start(|_| (200, chat_ok())).await;
    OpenAiCompatProvider::new(openai(&server.base, "anthropic/claude-3.7-sonnet"))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    let body = server.seen().remove(0).json();
    assert_eq!(
        body["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );

    let server = FakeHttp::start(|r| {
        if r.body.contains("\"ttl\"") {
            (
                400,
                json!({"error": {"message": "cache_control.ttl: Extra inputs are not permitted"}})
                    .to_string(),
            )
        } else {
            (200, chat_ok())
        }
    })
    .await;
    let provider = OpenAiCompatProvider::new(openai(&server.base, "claude-opus-5-5"));
    for _ in 0..2 {
        provider.complete_messages(loop_messages()).await.unwrap();
    }
    let seen = server.seen();
    let ttl: Vec<bool> = seen.iter().map(|r| r.body.contains("\"ttl\"")).collect();
    assert_eq!(ttl, [true, false, false]);
    assert!(seen.iter().all(|r| r.body.contains("cache_control")));
}

#[tokio::test]
async fn gateway_one_hour_writes_come_from_anthropics_breakdown_else_from_what_was_asked() {
    let server = FakeHttp::start(|_| {
        (
            200,
            json!({"choices": [{"message": {"role": "assistant", "content": "ok"}}],
                   "usage": {"prompt_tokens": 3000, "completion_tokens": 2,
                             "cache_creation_input_tokens": 2000,
                             "cache_creation": {"ephemeral_5m_input_tokens": 800,
                                                "ephemeral_1h_input_tokens": 1200}}})
            .to_string(),
        )
    })
    .await;
    let reply = OpenAiCompatProvider::new(openai(&server.base, "anthropic/claude-sonnet-5"))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    assert_eq!(reply.usage.cache_write, 2000);
    assert_eq!(reply.usage.cache_write_1h, 1200);

    let server = FakeHttp::start(|_| {
        (
            200,
            json!({"choices": [{"message": {"role": "assistant", "content": "ok"}}],
                   "usage": {"prompt_tokens": 3000, "completion_tokens": 2,
                             "prompt_tokens_details": {"cache_write_tokens": 2000}}})
            .to_string(),
        )
    })
    .await;
    let reply = OpenAiCompatProvider::new(openai(&server.base, "anthropic/claude-sonnet-5"))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    assert_eq!(reply.usage.cache_write_1h, 2000);
    // A model that writes by itself (no marks sent): never one-hour.
    let reply = OpenAiCompatProvider::new(openai(&server.base, "deepseek/deepseek-v4.1-flash"))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    assert_eq!(reply.usage.cache_write, 2000);
    assert_eq!(reply.usage.cache_write_1h, 0);
}
