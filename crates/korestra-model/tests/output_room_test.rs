// SPDX-License-Identifier: Apache-2.0
//! A streamed call gets the model's whole output allowance, and why a reply
//! ended is read. Seen in use with a model of a large output allowance at a high
//! effort: "The model could not compose a reply (provider failure: the provider
//! answered with no text (after 2 attempts))".
//!
//! Driven against a loopback replay of Bedrock's documented ConverseStream
//! frames, Chat Completions chunks and Responses API events.

#[path = "support/fake_http.rs"]
mod fake_http;
use fake_http::FakeHttp;

#[path = "support/aws_frames.rs"]
mod aws_frames;
use aws_frames::event;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::bedrock::{BedrockConfig, BedrockProvider};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{
    AgentMessage, AgentRequest, Effort, ModelService, Provider, ProviderOptions, StreamEvent,
    StreamSink,
};
use serde_json::json;

const OPUS: &str = "us.anthropic.claude-opus-5-5";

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

fn options(effort: &str, max_output_tokens: Option<u32>) -> ProviderOptions {
    ProviderOptions {
        effort: Some(effort.parse::<Effort>().unwrap()),
        max_output_tokens,
        ..Default::default()
    }
}

fn quiet_sink() -> StreamSink {
    Arc::new(|_: StreamEvent| {})
}

fn question() -> Vec<AgentMessage> {
    vec![
        AgentMessage {
            parts: Vec::new(),
            role: "system".into(),
            content: "rules".into(),
        },
        AgentMessage {
            parts: Vec::new(),
            role: "user".into(),
            content: "Plan the migration.".into(),
        },
    ]
}

fn request() -> AgentRequest {
    AgentRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        purpose: "custom agent".into(),
        messages: question(),
        allowed_ids: BTreeSet::new(),
        policy_epoch: "1".into(),
        budget: korestra_model::Budget {
            max_total_cost_micros: 10_000_000,
        },
        web_search: false,
        tools: Default::default(),
    }
}

/// A finished ConverseStream reply.
fn answered() -> Vec<u8> {
    [
        event("messageStart", json!({"role": "assistant"})),
        event(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"text": "Done."}}),
        ),
        event("contentBlockStop", json!({"contentBlockIndex": 0})),
        event("messageStop", json!({"stopReason": "end_turn"})),
        event(
            "metadata",
            json!({"usage": {"inputTokens": 100, "outputTokens": 2, "totalTokens": 102}}),
        ),
    ]
    .concat()
}

/// The failure seen: the model thought until its allowance ran out and
/// wrote no answer.
fn thought_to_the_limit(output_tokens: u64) -> Vec<u8> {
    [
        event("messageStart", json!({"role": "assistant"})),
        event(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "First the schema, then"}}}),
        ),
        event("messageStop", json!({"stopReason": "max_tokens"})),
        event(
            "metadata",
            json!({"usage": {"inputTokens": 3000, "outputTokens": output_tokens,
                             "totalTokens": 3000 + output_tokens}}),
        ),
    ]
    .concat()
}

async fn bedrock_server(reply: Vec<u8>) -> FakeHttp {
    FakeHttp::start_bytes(move |r| {
        if r.path.ends_with("/converse-stream") || r.path.ends_with("/converse") {
            (200, reply.clone())
        } else {
            (404, b"{}".to_vec())
        }
    })
    .await
}

fn max_tokens_sent(server: &FakeHttp) -> u64 {
    let body = server.seen().remove(0).json();
    body["inferenceConfig"]["maxTokens"]
        .as_u64()
        .unwrap_or_else(|| panic!("no maxTokens: {body}"))
}

// ------------------------------------------------ the output allowance

#[tokio::test]
async fn streamed_opus_5_5_at_xhigh_may_write_its_whole_128k() {
    let server = bedrock_server(answered()).await;
    let provider =
        BedrockProvider::new(bedrock(&server.base, OPUS)).with_options(options("xhigh", None));
    provider
        .complete_messages_streaming(question(), quiet_sink())
        .await
        .unwrap();
    assert_eq!(max_tokens_sent(&server), 128_000);
}

#[tokio::test]
async fn a_whole_reply_keeps_the_size_that_needs_no_streaming() {
    let server = FakeHttp::start(|_| {
        (
            200,
            json!({"output": {"message": {"role": "assistant", "content": [{"text": "Done."}]}},
                   "stopReason": "end_turn",
                   "usage": {"inputTokens": 10, "outputTokens": 2, "totalTokens": 12}})
            .to_string(),
        )
    })
    .await;
    let provider =
        BedrockProvider::new(bedrock(&server.base, OPUS)).with_options(options("xhigh", None));
    provider.complete_messages(question()).await.unwrap();
    // Timed as a whole, it may go quiet for its whole thinking: unchanged.
    assert_eq!(max_tokens_sent(&server), 16_000);
}

#[tokio::test]
async fn the_operators_allowance_is_kept_up_to_the_models_maximum() {
    for (set, sent) in [(40_000, 40_000), (500_000, 128_000), (4_000, 16_000)] {
        let server = bedrock_server(answered()).await;
        let provider = BedrockProvider::new(bedrock(&server.base, OPUS))
            .with_options(options("xhigh", Some(set)));
        provider
            .complete_messages_streaming(question(), quiet_sink())
            .await
            .unwrap();
        assert_eq!(
            max_tokens_sent(&server),
            sent,
            "LLM_MAX_OUTPUT_TOKENS={set}"
        );
    }
}

#[tokio::test]
async fn the_allowance_never_asks_for_more_than_the_window_has_left() {
    let server = bedrock_server(answered()).await;
    let provider =
        BedrockProvider::new(bedrock(&server.base, OPUS)).with_options(options("xhigh", None));
    ModelService::new(Box::new(provider), u64::MAX)
        .with_context_window(100_000)
        .run_custom_agent_step(&request(), Some(quiet_sink()))
        .await
        .unwrap();
    let sent = max_tokens_sent(&server);
    assert!(
        (80_000..100_000).contains(&sent),
        "a 100 000-token window minus the prompt and a margin: {sent}"
    );
}

#[tokio::test]
async fn a_bedrock_gpt_5_streamed_through_responses_gets_its_128k() {
    let server = FakeHttp::start(|_| {
        (
            200,
            [
                json!({"type": "response.output_text.delta", "item_id": "m1", "delta": "Done."}),
                json!({"type": "response.completed", "response": {"status": "completed",
                    "output": [], "usage": {"input_tokens": 10, "output_tokens": 2}}}),
            ]
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect(),
        )
    })
    .await;
    let provider = BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-5.5"))
        .with_options(options("high", None));
    provider
        .complete_messages_streaming(question(), quiet_sink())
        .await
        .unwrap();
    let body = server.seen().remove(0).json();
    assert_eq!(body["max_output_tokens"], 128_000, "{body}");
}

// ------------------------------------------------ why a reply ended

#[tokio::test]
async fn a_reply_that_thought_until_its_limit_is_named_and_not_retried() {
    let server = bedrock_server(thought_to_the_limit(128_000)).await;
    let provider =
        BedrockProvider::new(bedrock(&server.base, OPUS)).with_options(options("xhigh", None));
    let err = provider
        .complete_messages_streaming(question(), quiet_sink())
        .await
        .expect_err("no answer was written");
    let said = err.to_string();
    assert!(said.contains("whole output allowance"), "{said}");
    assert!(said.contains("128000 tokens"), "{said}");
    assert!(said.contains("effort"), "says what to change: {said}");
    assert!(!err.retryable(), "the same request ends the same way");
    assert_eq!(err.usage().map(|u| u.output), Some(128_000));
}

#[tokio::test]
async fn below_the_models_maximum_the_setting_to_raise_is_named() {
    let server = bedrock_server(thought_to_the_limit(40_000)).await;
    let provider = BedrockProvider::new(bedrock(&server.base, OPUS))
        .with_options(options("xhigh", Some(40_000)));
    let said = provider
        .complete_messages_streaming(question(), quiet_sink())
        .await
        .expect_err("no answer")
        .to_string();
    assert!(said.contains("LLM_MAX_OUTPUT_TOKENS"), "{said}");
    assert!(said.contains("128000"), "names the model's maximum: {said}");
}

#[tokio::test]
async fn the_gateway_asks_once_and_counts_the_tokens_it_paid_for() {
    let server = bedrock_server(thought_to_the_limit(128_000)).await;
    let provider =
        BedrockProvider::new(bedrock(&server.base, OPUS)).with_options(options("xhigh", None));
    let service = ModelService::new(Box::new(provider), u64::MAX).with_max_attempts(2);
    let err = service
        .run_custom_agent_step(&request(), Some(quiet_sink()))
        .await
        .expect_err("no answer");
    assert!(err.to_string().contains("whole output allowance"), "{err}");
    assert_eq!(server.seen().len(), 1, "not asked again unchanged");
    let used = service.usage();
    assert_eq!((used.calls, used.output), (1, 128_000));
}

#[tokio::test]
async fn a_bedrock_stream_that_ends_without_its_stop_event_is_a_cut_not_an_answer() {
    let server = bedrock_server(
        [
            event("messageStart", json!({"role": "assistant"})),
            event(
                "contentBlockDelta",
                json!({"contentBlockIndex": 0, "delta": {"text": "Step one is to"}}),
            ),
        ]
        .concat(),
    )
    .await;
    let provider =
        BedrockProvider::new(bedrock(&server.base, OPUS)).with_options(options("xhigh", None));
    let err = provider
        .complete_messages_streaming(question(), quiet_sink())
        .await
        .expect_err("half a sentence is not an answer");
    assert!(
        err.to_string().contains("before the reply was finished"),
        "{err}"
    );
    assert!(err.retryable(), "a cut may not happen again");
}

#[tokio::test]
async fn another_stop_reason_without_text_is_named() {
    let server = bedrock_server(
        [
            event("messageStart", json!({"role": "assistant"})),
            event("messageStop", json!({"stopReason": "content_filtered"})),
        ]
        .concat(),
    )
    .await;
    let provider =
        BedrockProvider::new(bedrock(&server.base, OPUS)).with_options(options("xhigh", None));
    let err = provider
        .complete_messages_streaming(question(), quiet_sink())
        .await
        .expect_err("no answer");
    assert!(err.to_string().contains("content_filtered"), "{err}");
}

#[tokio::test]
async fn a_whole_bedrock_reply_at_its_limit_is_named_too() {
    let server = FakeHttp::start(|_| {
        (
            200,
            json!({"output": {"message": {"role": "assistant", "content": [
                    {"reasoningContent": {"reasoningText": {"text": "First"}}}]}},
                   "stopReason": "max_tokens",
                   "usage": {"inputTokens": 10, "outputTokens": 21000, "totalTokens": 21010}})
            .to_string(),
        )
    })
    .await;
    let provider =
        BedrockProvider::new(bedrock(&server.base, OPUS)).with_options(options("xhigh", None));
    let err = provider
        .complete_messages(question())
        .await
        .expect_err("no answer");
    assert!(err.to_string().contains("whole output allowance"), "{err}");
}

#[tokio::test]
async fn chat_completions_that_ran_out_while_reasoning_are_named() {
    let server = FakeHttp::start(|_| {
        (
            200,
            [
                json!({"choices": [{"delta": {"reasoning_content": "First the schema"}}]}),
                json!({"choices": [{"delta": {}, "finish_reason": "length"}],
                       "usage": {"prompt_tokens": 50, "completion_tokens": 8192, "total_tokens": 8242}}),
            ]
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .chain(["data: [DONE]\n\n".to_string()])
            .collect(),
        )
    })
    .await;
    let provider = OpenAiCompatProvider::new(OpenAiCompatConfig {
        base_url: format!("{}/v1", server.base),
        api_key: "k".into(),
        model: "deepseek/deepseek-v4.1-flash".into(),
        timeout: Duration::from_secs(5),
    })
    .with_options(options("high", Some(8_192)));
    let err = provider
        .complete_messages_streaming(question(), quiet_sink())
        .await
        .expect_err("no answer");
    assert!(err.to_string().contains("whole output allowance"), "{err}");
    assert!(err.to_string().contains("8192 tokens"), "{err}");
    assert!(!err.retryable());
    assert_eq!(err.usage().map(|u| u.output), Some(8_192));
}

#[tokio::test]
async fn a_chat_completions_stream_that_ends_with_nothing_is_a_cut() {
    let server = FakeHttp::start(|_| {
        (
            200,
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"reasoning_content": "Thinking"}}]})
            ),
        )
    })
    .await;
    let provider = OpenAiCompatProvider::new(OpenAiCompatConfig {
        base_url: format!("{}/v1", server.base),
        api_key: "k".into(),
        model: "some-model".into(),
        timeout: Duration::from_secs(5),
    });
    let err = provider
        .complete_messages_streaming(question(), quiet_sink())
        .await
        .expect_err("no answer");
    assert!(
        err.to_string().contains("before the reply was finished"),
        "{err}"
    );
}

#[tokio::test]
async fn a_responses_answer_left_incomplete_at_its_limit_is_named() {
    let server = FakeHttp::start(|_| {
        (
            200,
            [
                json!({"type": "response.reasoning_summary_text.delta", "delta": "Weighing"}),
                json!({"type": "response.incomplete", "response": {"status": "incomplete",
                    "incomplete_details": {"reason": "max_output_tokens"},
                    "output": [{"type": "reasoning", "summary": []}],
                    "usage": {"input_tokens": 10, "output_tokens": 128000}}}),
            ]
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect(),
        )
    })
    .await;
    let provider = BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-5.5"))
        .with_options(options("high", None));
    let err = provider
        .complete_messages_streaming(question(), quiet_sink())
        .await
        .expect_err("no answer");
    assert!(err.to_string().contains("whole output allowance"), "{err}");
    assert!(!err.retryable());
}

// ------------------------------------------------ models Bedrock's table does not know

#[test]
fn litellms_max_output_tokens_is_read_and_its_legacy_max_tokens_is_not() {
    use korestra_model::litellm::{PriceBook, PriceHint};
    let book = PriceBook::parse(
        r#"{"deepseek.v3.2": {"input_cost_per_token": 6e-07, "output_cost_per_token": 1.7e-06,
              "litellm_provider": "bedrock_converse", "mode": "chat",
              "max_input_tokens": 163840, "max_output_tokens": 81920, "max_tokens": 163840},
            "qwen.qwen3-coder": {"input_cost_per_token": 2e-07, "output_cost_per_token": 8e-07,
              "litellm_provider": "bedrock_converse", "mode": "chat", "max_tokens": 262144}}"#,
    )
    .unwrap();
    let max = |m: &str| book.lookup(m, PriceHint::Bedrock).unwrap().max_output;
    assert_eq!(max("deepseek.v3.2"), Some(81_920));
    assert_eq!(max("qwen.qwen3-coder"), None);
}

#[tokio::test]
async fn a_model_bedrock_does_not_know_gets_the_lists_maximum_when_streamed() {
    let server = bedrock_server(answered()).await;
    let provider = BedrockProvider::new(bedrock(&server.base, "deepseek.v3.2")).with_options(
        ProviderOptions {
            model_max_output: Some(81_920),
            ..options("high", None)
        },
    );
    provider
        .complete_messages_streaming(question(), quiet_sink())
        .await
        .unwrap();
    assert_eq!(max_tokens_sent(&server), 81_920);
}
