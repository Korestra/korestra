// SPDX-License-Identifier: Apache-2.0
//! Tokens and prices of every model call:
//! a price per million tokens can be set, else it comes from the provider's
//! models list; input, output, cache reads and cache writes are priced.
//!
//! Shapes replayed from a gateway (`usage` with
//! `prompt_tokens_details.cached_tokens` and `cache_creation_input_tokens`;
//! `/models` with `pricing.prompt` / `completion` / `input_cache_read` /
//! `input_cache_write` in US dollars per token) and from AWS's documented
//! Converse `usage`.

#[path = "support/fake_http.rs"]
mod fake_http;
use fake_http::FakeHttp;

use std::time::Duration;

use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::bedrock::{BedrockConfig, BedrockProvider};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{
    catalog, AgentMessage, Budget, ExtractionRequest, ModelPrices, ModelService, Provider,
    TokenUsage,
};
use serde_json::json;

fn openai(base: &str) -> OpenAiCompatConfig {
    OpenAiCompatConfig {
        base_url: format!("{base}/v1"),
        api_key: "k".into(),
        model: "m".into(),
        timeout: Duration::from_secs(5),
    }
}

fn user(text: &str) -> Vec<AgentMessage> {
    vec![AgentMessage {
        parts: Vec::new(),
        role: "user".into(),
        content: text.into(),
    }]
}

fn close(a: Option<f64>, b: f64) -> bool {
    a.is_some_and(|a| (a - b).abs() < 1e-9)
}

#[test]
fn a_responses_style_usage_reports_its_cache_writes_too() {
    // AWS's GPT-5.6 Responses example: both cache parts under input details.
    let usage = TokenUsage::from_openai(&json!({
        "input_tokens": 2048, "output_tokens": 256, "total_tokens": 2304,
        "input_tokens_details": {"cached_tokens": 1024, "cache_write_tokens": 896}
    }));
    assert_eq!(
        usage,
        TokenUsage {
            calls: 1,
            input: 2048,
            cache_read: 1024,
            cache_write: 896,
            cache_write_1h: 0,
            output: 256,
        }
    );
}

#[tokio::test]
async fn an_openai_compatible_reply_reports_input_cache_read_cache_write_and_output() {
    // A gateway's: cache writes at the top level.
    let server = FakeHttp::start(|_| {
        (
            200,
            json!({"choices": [{"message": {"content": "ok"}}],
                   "usage": {"prompt_tokens": 1000, "completion_tokens": 200, "total_tokens": 1200,
                             "prompt_tokens_details": {"cached_tokens": 600},
                             "completion_tokens_details": {"reasoning_tokens": 150},
                             "cache_creation_input_tokens": 300}})
            .to_string(),
        )
    })
    .await;
    let reply = OpenAiCompatProvider::new(openai(&server.base))
        .complete_messages(user("hi"))
        .await
        .unwrap();
    assert_eq!(
        reply.usage,
        TokenUsage {
            calls: 1,
            input: 1000,
            cache_read: 600,
            cache_write: 300,
            cache_write_1h: 0,
            output: 200,
        },
        "input is the whole prompt; output includes reasoning"
    );

    // OpenRouter's documented place for cache writes.
    let server = FakeHttp::start(|_| {
        (
            200,
            json!({"choices": [{"message": {"content": "ok"}}],
                   "usage": {"prompt_tokens": 50, "completion_tokens": 5,
                             "prompt_tokens_details": {"cached_tokens": 10, "cache_write_tokens": 20}}})
            .to_string(),
        )
    })
    .await;
    let reply = OpenAiCompatProvider::new(openai(&server.base))
        .complete_messages(user("hi"))
        .await
        .unwrap();
    assert_eq!((reply.usage.cache_read, reply.usage.cache_write), (10, 20));
}

#[tokio::test]
async fn a_streamed_reply_asks_for_usage_and_reports_it() {
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n\
               data: {\"choices\":[],\"usage\":{\"prompt_tokens\":80,\"completion_tokens\":4,\
               \"prompt_tokens_details\":{\"cached_tokens\":64},\"cache_creation_input_tokens\":8}}\n\n\
               data: [DONE]\n\n";
    let server = FakeHttp::start(move |_| (200, sse.to_string())).await;
    let sink: korestra_model::StreamSink = std::sync::Arc::new(|_| {});
    let reply = OpenAiCompatProvider::new(openai(&server.base))
        .complete_messages_streaming(user("hi"), sink)
        .await
        .unwrap();
    assert_eq!(reply.text, "Hi");
    assert_eq!(
        reply.usage,
        TokenUsage {
            calls: 1,
            input: 80,
            cache_read: 64,
            cache_write: 8,
            cache_write_1h: 0,
            output: 4,
        }
    );
    assert_eq!(
        server.seen()[0].json()["stream_options"]["include_usage"],
        true,
        "OpenAI sends usage in a stream only when asked"
    );
}

#[tokio::test]
async fn bedrock_input_is_the_uncached_part_so_the_cached_parts_are_added() {
    let server = FakeHttp::start(|_| {
        (
            200,
            json!({"output": {"message": {"role": "assistant", "content": [{"text": "ok"}]}},
                   "stopReason": "end_turn",
                   "usage": {"inputTokens": 100, "outputTokens": 50, "totalTokens": 1050,
                             "cacheReadInputTokens": 600, "cacheWriteInputTokens": 300}})
            .to_string(),
        )
    })
    .await;
    let reply = BedrockProvider::new(BedrockConfig {
        region: "us-east-1".into(),
        api_key: "k".into(),
        model: "anthropic.claude-opus-5".into(),
        timeout: Duration::from_secs(5),
        runtime_endpoint: Some(server.base.clone()),
        control_endpoint: Some(server.base.clone()),
        mantle_endpoint: None,
    })
    .complete_messages(user("hi"))
    .await
    .unwrap();
    assert_eq!(
        reply.usage,
        TokenUsage {
            calls: 1,
            input: 1000,
            cache_read: 600,
            cache_write: 300,
            cache_write_1h: 0,
            output: 50,
        }
    );
}

#[tokio::test]
async fn the_service_counts_every_call_it_makes_even_one_whose_answer_is_unusable() {
    let server = FakeHttp::start(|_| {
        (
            200,
            json!({"choices": [{"message": {"content": "not the JSON asked for"}}],
                   "usage": {"prompt_tokens": 40, "completion_tokens": 7,
                             "prompt_tokens_details": {"cached_tokens": 30}}})
            .to_string(),
        )
    })
    .await;
    let svc = ModelService::new(
        Box::new(OpenAiCompatProvider::new(openai(&server.base))),
        u64::MAX,
    );
    assert_eq!(svc.usage(), TokenUsage::default());
    let request = ExtractionRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        purpose: "test".into(),
        evidence: vec![("rev-1".into(), "text".into())],
        policy_epoch: "1".into(),
        budget: Budget {
            max_total_cost_micros: 10_000_000,
        },
        project: None,
    };
    let _ = svc.run_extraction_lenient(&request).await;
    let _ = svc.run_extraction_lenient(&request).await;
    let calls = server.seen().len() as u64;
    assert!(calls >= 2);
    assert_eq!(
        svc.usage(),
        TokenUsage {
            calls,
            input: 40 * calls,
            cache_read: 30 * calls,
            cache_write: 0,
            cache_write_1h: 0,
            output: 7 * calls,
        }
    );
    // What was used since a point: one run's share of a shared connection.
    let before = svc.usage();
    let _ = svc.run_extraction_lenient(&request).await;
    assert_eq!(
        svc.usage().since(&before).input,
        40 * (server.seen().len() as u64 - calls)
    );
}

#[tokio::test]
async fn the_provider_model_list_gives_four_prices_per_million_tokens() {
    let server = FakeHttp::start(|_| {
        (
            200,
            json!({"data": [
                {"id": "deepseek/deepseek-v4.1-flash", "context_length": 1000000,
                 "pricing": {"prompt": "0.0000003", "completion": "0.0000012",
                             "input_cache_read": "0.000000006", "request": "0"}},
                {"id": "anthropic/claude-opus-5.5",
                 "pricing": {"prompt": "0.000004", "completion": "0.00002",
                             "input_cache_read": "0.0000002", "input_cache_write": "0.000005"}},
                {"id": "kilo-auto/balanced", "pricing": {"prompt": "-1", "completion": "-1"}},
                {"id": "local-model"}
            ]})
            .to_string(),
        )
    })
    .await;
    let models = catalog::list_openai(&format!("{}/v1", server.base), "k", Duration::from_secs(5))
        .await
        .unwrap();
    let flash = models[0].prices;
    assert!(close(flash.input, 0.3) && close(flash.output, 1.2));
    assert!(close(flash.cache_read, 0.006));
    assert_eq!(flash.cache_write, None, "not listed: unknown");
    let opus = models[1].prices;
    assert!(close(opus.cache_write, 5.0) && close(opus.cache_read, 0.2));
    assert_eq!(
        models[2].prices,
        ModelPrices::default(),
        "-1 means it varies"
    );
    assert_eq!(models[3].prices, ModelPrices::default());
}

#[test]
fn cost_prices_each_kind_of_token_and_is_unknown_without_input_and_output_prices() {
    let usage = TokenUsage {
        calls: 3,
        input: 1_000_000,
        cache_read: 600_000,
        cache_write: 300_000,
        cache_write_1h: 0,
        output: 200_000,
    };
    let opus = ModelPrices {
        input: Some(4.0),
        output: Some(20.0),
        cache_read: Some(0.2),
        cache_write: Some(5.0),
        cache_write_1h: None,
    };
    // 100k uncached × 4 + 600k × 0.2 + 300k × 5 + 200k × 20, per million.
    assert!(close(opus.cost(&usage), 0.4 + 0.12 + 1.5 + 4.0));

    // A cache price known nowhere costs what the tokens would uncached.
    let no_cache = ModelPrices {
        cache_read: None,
        cache_write: None,
        ..opus
    };
    assert!(close(no_cache.cost(&usage), 4.0 + 4.0));

    // No input or output price: unknown, never a guess.
    assert_eq!(
        ModelPrices {
            input: None,
            ..opus
        }
        .cost(&usage),
        None
    );
    assert_eq!(
        ModelPrices {
            output: None,
            ..opus
        }
        .cost(&usage),
        None
    );

    // The owner's settings first, field by field, then the provider's list.
    let settings = ModelPrices {
        input: Some(1.0),
        output: Some(2.0),
        ..Default::default()
    };
    let merged = settings.or(opus);
    assert_eq!(
        merged,
        ModelPrices {
            input: Some(1.0),
            output: Some(2.0),
            cache_read: Some(0.2),
            cache_write: Some(5.0),
            cache_write_1h: None,
        }
    );
}
