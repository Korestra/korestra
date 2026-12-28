// SPDX-License-Identifier: Apache-2.0
//! Model providers, reasoning effort and context windows.
//!
//! Bedrock is driven against a loopback replay of the documented Converse and
//! control-plane shapes (AWS docs); the OpenAI-compatible adapter
//! against the same kind of replay. A live Bedrock call needs the owner's key.

#[path = "support/fake_http.rs"]
mod fake_http;
use fake_http::FakeHttp;

use std::time::Duration;

use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::bedrock::{BedrockConfig, BedrockProvider};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{
    catalog, estimate_tokens, AgentMessage, Budget, Effort, ExtractionRequest, GatewayError,
    ModelService, Provider, ProviderFailure, ProviderOptions,
};
use serde_json::{json, Value};

fn converse_ok(text: &str) -> String {
    json!({
        "output": {"message": {"role": "assistant", "content": [
            {"reasoningContent": {"reasoningText": {"text": "private thoughts", "signature": "sig"}}},
            {"text": text}
        ]}},
        "stopReason": "end_turn",
        "usage": {"inputTokens": 11, "outputTokens": 7, "totalTokens": 18}
    })
    .to_string()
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

fn options(effort: Option<&str>) -> ProviderOptions {
    ProviderOptions {
        effort: effort.map(|e| e.parse::<Effort>().unwrap()),
        max_output_tokens: None,
        model_max_output: None,
        web_search: None,
        cache_ttl: Default::default(),
    }
}

async fn one_call(model: &str, effort: Option<&str>) -> fake_http::Recorded {
    let server = FakeHttp::start(|_| (200, converse_ok("hello"))).await;
    let provider = BedrockProvider::new(bedrock(&server.base, model)).with_options(options(effort));
    let reply = provider
        .complete_messages(vec![
            AgentMessage {
                parts: Vec::new(),
                role: "system".into(),
                content: "You are careful.".into(),
            },
            AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: "first".into(),
            },
            AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: "second".into(),
            },
        ])
        .await
        .expect("converse ok");
    assert_eq!(
        reply.text, "hello",
        "only text blocks; reasoning is never returned"
    );
    assert_eq!(reply.total_tokens, Some(18));
    server.seen().remove(0)
}

#[tokio::test]
async fn bedrock_converse_with_an_api_key_and_adaptive_thinking_for_a_new_claude() {
    let req = one_call("us.anthropic.claude-opus-5", Some("high")).await;
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/model/us.anthropic.claude-opus-5/converse");
    assert_eq!(req.header("authorization"), Some("Bearer bedrock-test-key"));
    let body = req.json();
    assert_eq!(
        body["system"],
        json!([{"text": "You are careful."}, {"cachePoint": {"type": "default", "ttl": "1h"}}])
    );
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": [{"text": "first\n\nsecond"}]}]),
        "consecutive same-role messages are merged"
    );
    assert_eq!(
        body["additionalModelRequestFields"],
        json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "high"}})
    );
    assert!(
        body["inferenceConfig"].get("temperature").is_none(),
        "thinking is incompatible with temperature"
    );
    assert!(body["inferenceConfig"]["maxTokens"].as_u64().unwrap() >= 8192);
}

#[tokio::test]
async fn each_bedrock_family_gets_its_own_reasoning_fields() {
    // Older Claude: a fixed thinking budget, and room above it.
    let req = one_call("anthropic.claude-sonnet-4-5-20250929-v1:0", Some("medium")).await;
    assert_eq!(
        req.path, "/model/anthropic.claude-sonnet-4-5-20250929-v1%3A0/converse",
        "the model id is path-encoded"
    );
    let body = req.json();
    assert_eq!(
        body["additionalModelRequestFields"],
        json!({"thinking": {"type": "enabled", "budget_tokens": 6144}})
    );
    assert!(body["inferenceConfig"]["maxTokens"].as_u64().unwrap() > 6144);

    // Adaptive-only Claude cannot turn thinking off: "none" becomes low.
    let body = one_call("anthropic.claude-fable-5-1", Some("none"))
        .await
        .json();
    assert_eq!(
        body["additionalModelRequestFields"],
        json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "low"}})
    );
    // …while Sonnet 5 can, explicitly.
    let body = one_call("us.anthropic.claude-sonnet-5", Some("none"))
        .await
        .json();
    assert_eq!(
        body["additionalModelRequestFields"],
        json!({"thinking": {"type": "disabled"}})
    );
    // xhigh only where it exists (Opus 4.6 has max but not xhigh); otherwise high.
    let body = one_call("anthropic.claude-opus-4-6-v1", Some("xhigh"))
        .await
        .json();
    assert_eq!(
        body["additionalModelRequestFields"]["output_config"]["effort"],
        "high"
    );

    let body = one_call("openai.gpt-oss-120b-1:0", Some("high"))
        .await
        .json();
    assert_eq!(
        body["additionalModelRequestFields"],
        json!({"reasoning_effort": "high"})
    );

    let body = one_call("us.amazon.nova-2-lite-v1:0", Some("high"))
        .await
        .json();
    assert_eq!(
        body["additionalModelRequestFields"],
        json!({"reasoningConfig": {"type": "enabled", "maxReasoningEffort": "high"}})
    );
    assert!(
        body.get("inferenceConfig")
            .is_none_or(|c| c.get("temperature").is_none() && c.get("maxTokens").is_none()),
        "Nova at high effort rejects temperature and maxTokens: {body}"
    );

    // No effort configured: nothing is sent.
    let body = one_call("us.anthropic.claude-opus-5", None).await.json();
    assert!(body.get("additionalModelRequestFields").is_none(), "{body}");
    // A model AWS documents no control for is asked the way gpt-oss is.
    let body = one_call("deepseek.v3-v1:0", Some("high")).await.json();
    assert_eq!(
        body["additionalModelRequestFields"],
        json!({"reasoning_effort": "high"})
    );
    // …and nothing without an effort.
    let body = one_call("deepseek.v3.2", None).await.json();
    assert!(body.get("additionalModelRequestFields").is_none(), "{body}");
}

/// Every model shows the effort levels it takes. The levels each model takes
/// (the Claude API's thinking table): Haiku 5.5 thinks adaptively at low–max
/// and may be turned off; Opus 5.5 and Sonnet 5.5 refuse "disabled"; Opus 4.8
/// takes adaptive thinking (it refuses budget_tokens); Opus 4.6 has max but
/// no xhigh; Haiku 4.5 keeps a thinking budget; every model Korestra has no family
/// for is offered low, medium and high.
#[test]
fn bedrock_efforts_follow_each_model() {
    use korestra_model::bedrock::efforts_for;
    let all = ["none", "low", "medium", "high", "xhigh", "max"];
    for (model, expected) in [
        ("global.anthropic.claude-haiku-5-5", &all[..]),
        ("us.anthropic.claude-opus-5-6", &all[1..]),
        ("us.anthropic.claude-sonnet-5-6", &all[1..]),
        // Unreleased future Claude versions/lineages default to always-on adaptive.
        ("us.anthropic.claude-opus-5-7", &all[1..]),
        ("global.anthropic.claude-opus-6", &all[1..]),
        ("global.anthropic.claude-aurora-1", &all[1..]),
        ("us.openai.gpt-7", &all[..]),
        ("us.anthropic.claude-opus-5-5", &all[1..]),
        ("us.anthropic.claude-sonnet-5-5", &all[1..]),
        ("us.anthropic.claude-sonnet-5", &all[..]),
        ("us.anthropic.claude-opus-5", &all[..]),
        ("global.anthropic.claude-fable-5-1", &all[1..]),
        ("us.anthropic.claude-opus-4-8", &all[..]),
        ("us.anthropic.claude-opus-4-7", &all[..]),
        (
            "us.anthropic.claude-opus-4-6-v1",
            &["none", "low", "medium", "high", "max"][..],
        ),
        ("us.anthropic.claude-haiku-4-5-20251001-v1:0", &all[..4]),
        ("deepseek.v3.2", &all[1..4]),
        ("qwen.qwen3-32b-v1:0", &all[1..4]),
        ("moonshot.kimi-k2-thinking", &all[1..4]),
        ("anthropic.claude-3-haiku-20240307-v1:0", &[][..]),
    ] {
        assert_eq!(efforts_for(model), expected, "{model}");
    }
}

#[tokio::test]
async fn bedrock_recovers_dynamically_when_a_model_refuses_disabled_thinking_or_xhigh_effort() {
    let server = FakeHttp::start(|r| {
        let body = r.json();
        let fields = &body["additionalModelRequestFields"];
        if fields["thinking"]["type"] == "disabled" {
            return (
                400,
                json!({"message": "\"thinking.type.disabled\" is not supported for this model"})
                    .to_string(),
            );
        }
        if fields["output_config"]["effort"] == "xhigh" {
            return (
                400,
                json!({"message": "output_config.effort: xhigh is not supported for this model"})
                    .to_string(),
            );
        }
        (200, converse_ok("ok"))
    })
    .await;

    // A model whose family initially allowed `thinking: disabled` refuses it at
    // runtime -> retries with adaptive low effort and remembers it.
    let model = "global.anthropic.claude-haiku-5-5";
    let provider =
        BedrockProvider::new(bedrock(&server.base, model)).with_options(options(Some("none")));
    provider.complete("hi".into()).await.unwrap();
    let seen = server.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[1].json()["additionalModelRequestFields"],
        json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "low"}})
    );
    assert!(
        seen[1].json()["inferenceConfig"]["maxTokens"]
            .as_u64()
            .unwrap()
            >= 16_000,
        "adaptive fallback gets thinking room"
    );

    // Second provider for the same endpoint + model remembers the refusal.
    let provider2 =
        BedrockProvider::new(bedrock(&server.base, model)).with_options(options(Some("none")));
    provider2.complete("hi again".into()).await.unwrap();
    assert_eq!(
        server.seen().len(),
        3,
        "no second 400 after refusal remembered"
    );

    // A model that refuses `xhigh` steps down to `high` and remembers it.
    let xhigh_provider =
        BedrockProvider::new(bedrock(&server.base, model)).with_options(options(Some("xhigh")));
    xhigh_provider.complete("deep".into()).await.unwrap();
    let seen = server.seen();
    assert_eq!(seen.len(), 5);
    assert_eq!(
        seen[4].json()["additionalModelRequestFields"]["output_config"]["effort"],
        "high"
    );
}

#[tokio::test]
async fn new_claude_models_on_bedrock_think_adaptively_at_the_effort_asked() {
    for (model, effort, sent) in [
        (
            "global.anthropic.claude-haiku-5-5",
            "high",
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "high"}}),
        ),
        (
            "global.anthropic.claude-haiku-5-5",
            "none",
            json!({"thinking": {"type": "disabled"}}),
        ),
        (
            "us.anthropic.claude-opus-4-8",
            "medium",
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "medium"}}),
        ),
        (
            "us.anthropic.claude-opus-4-7",
            "xhigh",
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "xhigh"}}),
        ),
        // Opus 5.5, Sonnet 5.5, Opus 5.6 and Sonnet 5.6 refuse "disabled": none becomes low.
        (
            "us.anthropic.claude-opus-5-6",
            "none",
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "low"}}),
        ),
        (
            "us.anthropic.claude-sonnet-5-6",
            "none",
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "low"}}),
        ),
        (
            "us.anthropic.claude-opus-5-5",
            "none",
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "low"}}),
        ),
        (
            "us.anthropic.claude-sonnet-5-5",
            "none",
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "low"}}),
        ),
        (
            "global.anthropic.claude-fable-5-1",
            "max",
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "max"}}),
        ),
    ] {
        let body = one_call(model, Some(effort)).await.json();
        assert_eq!(
            body["additionalModelRequestFields"], sent,
            "{model} {effort}"
        );
    }
}

/// A model that refuses `reasoning_effort` is asked again without it, and no
/// later call (nor a later run's provider) sends it again.
#[tokio::test]
async fn a_bedrock_model_that_refuses_reasoning_effort_is_asked_again_without_it() {
    let server = FakeHttp::start(|r| {
        if r.body.contains("reasoning_effort") {
            (
                400,
                json!({"message": "The model returned the following errors: Malformed input request: extraneous key [reasoning_effort] is not permitted, please reformat your input and try again."})
                    .to_string(),
            )
        } else {
            (200, converse_ok("answered"))
        }
    })
    .await;
    let model = "qwen.qwen3-coder-next-v1:0";
    let provider =
        BedrockProvider::new(bedrock(&server.base, model)).with_options(options(Some("medium")));
    for _ in 0..2 {
        let reply = provider.complete_messages(loop_messages()).await.unwrap();
        assert_eq!(reply.text, "answered");
    }
    BedrockProvider::new(bedrock(&server.base, model))
        .with_options(options(Some("high")))
        .complete_messages(loop_messages())
        .await
        .unwrap();
    let sent: Vec<bool> = server
        .seen()
        .iter()
        .map(|r| r.body.contains("reasoning_effort"))
        .collect();
    assert_eq!(
        sent,
        [true, false, false, false],
        "refused once, then never sent"
    );
}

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

async fn body_for(model: &str, messages: Vec<AgentMessage>) -> Value {
    let server = FakeHttp::start(|_| (200, converse_ok("ok"))).await;
    BedrockProvider::new(bedrock(&server.base, model))
        .complete_messages(messages)
        .await
        .expect("converse ok");
    server.seen().remove(0).json()
}

#[tokio::test]
async fn bedrock_claude_is_asked_to_cache_the_rules_and_the_last_two_user_turns() {
    // Claude 4.5 onward: the one-hour cache, the default
    // (`cache_ttl_test.rs`).
    let cache = json!({"cachePoint": {"type": "default", "ttl": "1h"}});
    let body = body_for("us.anthropic.claude-sonnet-4-6", loop_messages()).await;
    assert_eq!(body["system"], json!([{"text": "rules"}, cache]));
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": [{"text": "u1"}]},
            {"role": "assistant", "content": [{"text": "a1"}]},
            {"role": "user", "content": [{"text": "u2"}, cache]},
            {"role": "assistant", "content": [{"text": "a2"}]},
            {"role": "user", "content": [{"text": "u3"}, cache]},
        ]),
        "the older mark is where the previous call wrote, so this call reads it"
    );

    // A one-shot prompt is never sent again: only the rules are marked.
    let body = body_for(
        "anthropic.claude-haiku-4-5-20251001-v1:0",
        vec![msg("system", "rules"), msg("user", "evidence")],
    )
    .await;
    assert_eq!(body["system"], json!([{"text": "rules"}, cache]));
    assert_eq!(
        body["messages"][0]["content"],
        json!([{"text": "evidence"}])
    );
    let body = body_for("anthropic.claude-opus-5", vec![msg("user", "one prompt")]).await;
    assert!(!body.to_string().contains("cachePoint"), "{body}");
}

#[tokio::test]
async fn bedrock_models_without_explicit_caching_are_sent_no_cache_points() {
    // GPT-5 onward cache through the Responses API instead
    // (`prompt_cache_test.rs`).
    for model in [
        "openai.gpt-oss-120b-1:0",
        "us.amazon.nova-2-lite-v1:0",
        "anthropic.claude-3-haiku-20240307-v1:0",
        "deepseek.v3-v1:0",
    ] {
        let body = body_for(model, loop_messages()).await;
        assert!(!body.to_string().contains("cachePoint"), "{model}: {body}");
    }
}

#[tokio::test]
async fn a_bedrock_refusal_of_cache_points_is_retried_without_them_and_not_sent_again() {
    let server = FakeHttp::start(|req| {
        if req.body.contains("cachePoint") {
            (
                400,
                json!({"message": "The model does not support the cachePoint field."}).to_string(),
            )
        } else {
            (200, converse_ok("ok"))
        }
    })
    .await;
    let provider = BedrockProvider::new(bedrock(&server.base, "anthropic.claude-opus-4-8"));
    for _ in 0..2 {
        let reply = provider
            .complete_messages(loop_messages())
            .await
            .expect("answered without cache points");
        assert_eq!(reply.text, "ok");
    }
    let sent: Vec<bool> = server
        .seen()
        .iter()
        .map(|r| r.body.contains("cachePoint"))
        .collect();
    assert_eq!(sent, [true, false, false]);
}

fn service(provider: impl Provider + 'static) -> ModelService {
    ModelService::new(Box::new(provider), u64::MAX).with_call_timeout(Duration::from_secs(5))
}

fn extraction(text: &str) -> ExtractionRequest {
    ExtractionRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        purpose: "test".into(),
        evidence: vec![("rev-1".into(), text.into())],
        policy_epoch: "1".into(),
        budget: Budget {
            max_total_cost_micros: 10_000_000,
        },
        project: None,
    }
}

#[tokio::test]
async fn provider_failures_are_named_and_only_transient_ones_are_retried() {
    // Too long: named, and not retried.
    let server = FakeHttp::start(|_| {
        (
            400,
            json!({"message": "Input is too long for requested model."}).to_string(),
        )
    })
    .await;
    let svc = service(BedrockProvider::new(bedrock(
        &server.base,
        "anthropic.claude-opus-5",
    )));
    let err = svc
        .run_extraction_lenient(&extraction("some text"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, GatewayError::ContextTooLong { .. }),
        "{err:?}"
    );
    assert_eq!(server.seen().len(), 1, "a too-long prompt is not retried");

    // Throttled: retried.
    let server =
        FakeHttp::start(|_| (429, json!({"message": "Too many requests"}).to_string())).await;
    let svc = service(BedrockProvider::new(bedrock(
        &server.base,
        "anthropic.claude-opus-5",
    )));
    let err = svc
        .run_extraction_lenient(&extraction("x"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("rate limited"), "{err}");
    assert_eq!(server.seen().len(), 3);

    // Bad key: named, not retried.
    let server =
        FakeHttp::start(|_| (403, json!({"message": "Invalid API key"}).to_string())).await;
    let svc = service(BedrockProvider::new(bedrock(
        &server.base,
        "anthropic.claude-opus-5",
    )));
    let err = svc
        .run_extraction_lenient(&extraction("x"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("authentication"), "{err}");
    assert_eq!(server.seen().len(), 1);

    // OpenAI-style context error, same treatment.
    let server = FakeHttp::start(|_| {
        (
            400,
            json!({"error": {"code": "context_length_exceeded",
                               "message": "This model's maximum context length is 8192 tokens."}})
            .to_string(),
        )
    })
    .await;
    let svc = service(OpenAiCompatProvider::new(openai(&server.base)));
    let err = svc
        .run_extraction_lenient(&extraction("x"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, GatewayError::ContextTooLong { .. }),
        "{err:?}"
    );
    assert_eq!(server.seen().len(), 1);

    // A disconnect is not a "timeout" any more: it says what happened.
    let direct = OpenAiCompatProvider::new(OpenAiCompatConfig {
        base_url: "http://127.0.0.1:9/v1".into(),
        ..openai("http://unused")
    });
    let failure = direct.complete("x".into()).await.unwrap_err();
    assert!(
        matches!(failure, ProviderFailure::Disconnected(_)),
        "{failure:?}"
    );
}

fn openai(base: &str) -> OpenAiCompatConfig {
    OpenAiCompatConfig {
        base_url: format!("{base}/v1"),
        api_key: "k".into(),
        model: "glm-test".into(),
        timeout: Duration::from_secs(5),
    }
}

fn chat_ok(text: &str) -> String {
    json!({"choices": [{"message": {"role": "assistant", "content": text}}],
           "usage": {"total_tokens": 3}})
    .to_string()
}

#[tokio::test]
async fn openai_compatible_sends_reasoning_effort_and_drops_it_once_if_refused() {
    let server = FakeHttp::start(|r| {
        if r.json().get("reasoning_effort").is_some() {
            (400, json!({"error": {"message": "Unrecognized request argument supplied: reasoning_effort"}}).to_string())
        } else {
            (200, chat_ok("fine"))
        }
    })
    .await;
    let provider =
        OpenAiCompatProvider::new(openai(&server.base)).with_options(options(Some("high")));
    assert_eq!(provider.complete("a".into()).await.unwrap().text, "fine");
    assert_eq!(provider.complete("b".into()).await.unwrap().text, "fine");
    let seen = server.seen();
    assert_eq!(
        seen.len(),
        3,
        "sent with it, refused, re-sent without; then never again"
    );
    assert_eq!(seen[0].json()["reasoning_effort"], "high");
    assert!(seen[1].json().get("reasoning_effort").is_none());
    assert!(seen[2].json().get("reasoning_effort").is_none());

    // An endpoint that accepts it keeps getting it.
    let server = FakeHttp::start(|_| (200, chat_ok("ok"))).await;
    let provider =
        OpenAiCompatProvider::new(openai(&server.base)).with_options(options(Some("low")));
    provider.complete("a".into()).await.unwrap();
    provider.complete("b".into()).await.unwrap();
    assert!(server
        .seen()
        .iter()
        .all(|r| r.json()["reasoning_effort"] == "low"));
}

#[tokio::test]
async fn a_prompt_over_the_context_budget_is_refused_before_any_call() {
    let server = FakeHttp::start(|_| (200, chat_ok("{}"))).await;
    let svc = service(OpenAiCompatProvider::new(openai(&server.base)))
        .with_context_window(4_000)
        .with_max_output_tokens(1_000);
    assert!(svc.input_budget_tokens() < 3_000);
    let huge = "word ".repeat(20_000);
    let err = svc
        .run_extraction_lenient(&extraction(&huge))
        .await
        .unwrap_err();
    match err {
        GatewayError::ContextTooLong {
            estimated, budget, ..
        } => {
            assert!(estimated > budget, "{estimated} > {budget}")
        }
        other => panic!("{other:?}"),
    }
    assert!(
        server.seen().is_empty(),
        "no tokens spent on a prompt that cannot fit"
    );
}

#[test]
fn token_estimates_are_conservative() {
    let english = "The invoice service uses Stripe for card payments.";
    assert!(estimate_tokens(english) >= english.len() / 4);
    // Characters outside ASCII (Hindi, CJK, emoji) count one token each.
    assert_eq!(estimate_tokens("चालान"), "चालान".chars().count());
    assert_eq!(estimate_tokens(""), 0);
}

/// An OpenRouter-style list says more than a name and a window: the most a
/// model writes (`top_provider.max_completion_tokens`), its window when only
/// `top_provider` has it, and whether it reasons at all
/// (`supported_parameters`).
#[tokio::test]
async fn an_openrouter_style_list_gives_output_room_window_and_reasoning() {
    let server = FakeHttp::start(|r| match r.path.as_str() {
        "/v1/models" => (
            200,
            json!({"data": [
                {"id": "x-ai/grok-4.7", "name": "SpaceXAI: Grok 4.7", "context_length": 500000,
                 "top_provider": {"context_length": 500000, "max_completion_tokens": 450000},
                 "supported_parameters": ["max_tokens", "reasoning", "reasoning_effort", "tools"]},
                {"id": "acme/plain", "name": "Acme: Plain",
                 "top_provider": {"context_length": 32768, "max_completion_tokens": 4096},
                 "supported_parameters": ["max_tokens", "tools"]},
                {"id": "acme/unknown"}
            ]})
            .to_string(),
        ),
        _ => (404, "{}".into()),
    })
    .await;
    let models = catalog::list_openai(&format!("{}/v1", server.base), "k", Duration::from_secs(5))
        .await
        .expect("listed");
    let grok = &models[0];
    assert_eq!(grok.label.as_deref(), Some("SpaceXAI: Grok 4.7"));
    assert_eq!(grok.max_output_tokens, Some(450_000));
    assert!(grok.efforts.contains(&"high".to_string()), "{grok:?}");
    let plain = &models[1];
    assert_eq!(
        plain.context_tokens,
        Some(32_768),
        "window from top_provider"
    );
    assert_eq!(plain.max_output_tokens, Some(4_096));
    assert!(
        plain.efforts.is_empty(),
        "a model without reasoning has no effort: {plain:?}"
    );
    // A list that says nothing about parameters keeps the usual efforts.
    assert!(!models[2].efforts.is_empty());
    assert_eq!(models[2].max_output_tokens, None);
}

#[tokio::test]
async fn models_are_listed_from_an_openai_style_endpoint_and_from_bedrock() {
    let server = FakeHttp::start(|r| match r.path.as_str() {
        "/v1/models" => (
            200,
            json!({"object": "list", "data": [
                {"id": "glm-5.3-flash", "label": "GLM 5.3 Flash", "context_length": 1000000},
                {"id": "qwen3.7-max", "label": "Qwen3.7 Max", "context_length": null},
                {"id": "plain-model"}
            ]})
            .to_string(),
        ),
        _ => (404, "{}".into()),
    })
    .await;
    let models = catalog::list_openai(&format!("{}/v1", server.base), "k", Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(models.len(), 3);
    assert_eq!(models[0].id, "glm-5.3-flash");
    assert_eq!(models[0].label.as_deref(), Some("GLM 5.3 Flash"));
    assert_eq!(models[0].context_tokens, Some(1_000_000));
    assert_eq!(models[1].context_tokens, None);
    assert_eq!(server.seen()[0].header("authorization"), Some("Bearer k"));

    let server = FakeHttp::start(|r| {
        if r.path.starts_with("/foundation-models") {
            (200, json!({"modelSummaries": [
                {"modelId": "anthropic.claude-opus-5", "modelName": "Claude Opus 5", "providerName": "Anthropic",
                 "outputModalities": ["TEXT"], "inferenceTypesSupported": ["INFERENCE_PROFILE"],
                 "modelLifecycle": {"status": "ACTIVE"}},
                {"modelId": "openai.gpt-oss-120b-1:0", "modelName": "gpt-oss-120b", "providerName": "OpenAI",
                 "outputModalities": ["TEXT"], "inferenceTypesSupported": ["ON_DEMAND"],
                 "modelLifecycle": {"status": "ACTIVE"}},
                {"modelId": "amazon.titan-image-generator-v2:0", "modelName": "Titan Image", "providerName": "Amazon",
                 "outputModalities": ["IMAGE"], "inferenceTypesSupported": ["ON_DEMAND"],
                 "modelLifecycle": {"status": "ACTIVE"}},
                {"modelId": "anthropic.claude-v2", "modelName": "Claude 2", "providerName": "Anthropic",
                 "outputModalities": ["TEXT"], "inferenceTypesSupported": ["ON_DEMAND"],
                 "modelLifecycle": {"status": "LEGACY"}}
            ]}).to_string())
        } else if r.path.starts_with("/inference-profiles") {
            (200, json!({"inferenceProfileSummaries": [
                {"inferenceProfileId": "us.anthropic.claude-opus-5", "inferenceProfileName": "US Anthropic Claude Opus 5",
                 "status": "ACTIVE", "type": "SYSTEM_DEFINED", "models": []}
            ]}).to_string())
        } else {
            (404, "{}".into())
        }
    })
    .await;
    let models = catalog::list_bedrock(&bedrock(&server.base, "unused"))
        .await
        .unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["us.anthropic.claude-opus-5", "openai.gpt-oss-120b-1:0"],
        "invocable text models only: profiles, and on-demand base models"
    );
    assert_eq!(models[0].context_tokens, Some(1_000_000));
    assert!(models[0].efforts.contains(&"max".to_string()));
    assert_eq!(models[1].context_tokens, Some(1_000_000));
    assert_eq!(models[1].efforts, vec!["low", "medium", "high"]);
    let seen = server.seen();
    assert!(seen
        .iter()
        .all(|r| r.header("authorization") == Some("Bearer bedrock-test-key")));
    assert!(
        seen.iter().any(|r| r.path.contains("type=SYSTEM_DEFINED")),
        "{seen:?}"
    );
    let _: Value = Value::Null;
}

/// The chat's text arrives as the model writes it.
#[tokio::test]
async fn openai_compatible_streams_text_as_it_arrives() {
    let sse = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"let me think\"}}]}\n\n\
               data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
               data: {\"choices\":[{\"delta\":{\"content\":\"lo [M1].\"}}]}\n\n\
               data: [DONE]\n\n";
    let server = FakeHttp::start(move |_| (200, sse.to_string())).await;
    let provider = OpenAiCompatProvider::new(openai(&server.base));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_seen = seen.clone();
    let sink: korestra_model::StreamSink =
        std::sync::Arc::new(move |e: korestra_model::StreamEvent| {
            sink_seen.lock().unwrap().push(e)
        });
    let reply = provider
        .complete_messages_streaming(
            vec![AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: "Hi".into(),
            }],
            sink,
        )
        .await
        .unwrap();
    assert_eq!(reply.text, "Hello [M1].");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            // The reasoning's words are passed on for the Thinking panel.
            korestra_model::StreamEvent::Reasoning("let me think".into()),
            korestra_model::StreamEvent::Text("Hel".into()),
            korestra_model::StreamEvent::Text("lo [M1].".into()),
        ]
    );
    assert_eq!(server.seen()[0].json()["stream"], true);

    // An endpoint that ignores `stream` still answers, all at once.
    let server = FakeHttp::start(|_| (200, chat_ok("whole answer"))).await;
    let provider = OpenAiCompatProvider::new(openai(&server.base));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_seen = seen.clone();
    let sink: korestra_model::StreamSink =
        std::sync::Arc::new(move |e: korestra_model::StreamEvent| {
            sink_seen.lock().unwrap().push(e)
        });
    let reply = provider
        .complete_messages_streaming(
            vec![AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: "Hi".into(),
            }],
            sink,
        )
        .await
        .unwrap();
    assert_eq!(reply.text, "whole answer");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![korestra_model::StreamEvent::Text("whole answer".into())]
    );
}
