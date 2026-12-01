// SPDX-License-Identifier: Apache-2.0
//! Chat replies stream word by word on every provider, and the model's
//! reasoning is passed on as text for the chat's Thinking panel, which a person
//! opens to see what the model is thinking.
//!
//! Bedrock is driven against a loopback replay of the documented
//! ConverseStream event-stream frames and the Responses API's events.

#[path = "support/fake_http.rs"]
mod fake_http;
use fake_http::FakeHttp;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use korestra_model::bedrock::{BedrockConfig, BedrockProvider};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{AgentMessage, Effort, Provider, ProviderOptions, StreamEvent, StreamSink};
use serde_json::{json, Value};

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

fn effort(e: &str) -> ProviderOptions {
    ProviderOptions {
        effort: Some(e.parse::<Effort>().unwrap()),
        max_output_tokens: None,
        model_max_output: None,
        web_search: None,
        cache_ttl: Default::default(),
    }
}

fn recording_sink() -> (StreamSink, Arc<Mutex<Vec<StreamEvent>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink_seen = seen.clone();
    let sink: StreamSink = Arc::new(move |e: StreamEvent| sink_seen.lock().unwrap().push(e));
    (sink, seen)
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
            content: "How are refunds reconciled?".into(),
        },
    ]
}

// ------------------------------------------------ AWS event-stream frames

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for b in bytes {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// One frame as AWS documents it: total length, headers length, prelude CRC,
/// string headers, the JSON payload, message CRC.
fn frame(headers: &[(&str, &str)], payload: &Value) -> Vec<u8> {
    let mut h = Vec::new();
    for (name, value) in headers {
        h.push(name.len() as u8);
        h.extend_from_slice(name.as_bytes());
        h.push(7);
        h.extend_from_slice(&(value.len() as u16).to_be_bytes());
        h.extend_from_slice(value.as_bytes());
    }
    let body = payload.to_string().into_bytes();
    let total = 12 + h.len() + body.len() + 4;
    let mut out = Vec::new();
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(&(h.len() as u32).to_be_bytes());
    let prelude = crc32(&out);
    out.extend_from_slice(&prelude.to_be_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(&body);
    let message = crc32(&out);
    out.extend_from_slice(&message.to_be_bytes());
    out
}

fn event(kind: &str, payload: Value) -> Vec<u8> {
    frame(
        &[
            (":event-type", kind),
            (":content-type", "application/json"),
            (":message-type", "event"),
        ],
        &payload,
    )
}

fn converse_stream() -> Vec<u8> {
    [
        event("messageStart", json!({"role": "assistant"})),
        event(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "Weighing the "}}}),
        ),
        event(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "runbook."}}}),
        ),
        event(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"signature": "sig"}}}),
        ),
        event("contentBlockStop", json!({"contentBlockIndex": 0})),
        event(
            "contentBlockDelta",
            json!({"contentBlockIndex": 1, "delta": {"text": "Refunds are "}}),
        ),
        event(
            "contentBlockDelta",
            json!({"contentBlockIndex": 1, "delta": {"text": "reconciled nightly [M1]."}}),
        ),
        event("contentBlockStop", json!({"contentBlockIndex": 1})),
        event("messageStop", json!({"stopReason": "end_turn"})),
        event(
            "metadata",
            json!({"usage": {"inputTokens": 1200, "outputTokens": 40, "totalTokens": 1240,
                             "cacheReadInputTokens": 1000},
                   "metrics": {"latencyMs": 900}}),
        ),
    ]
    .concat()
}

#[test]
fn the_test_crc_is_the_standard_one() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
}

#[tokio::test]
async fn bedrock_converse_streams_text_and_reasoning_as_they_arrive() {
    let server = FakeHttp::start_bytes(|r| {
        if r.path.ends_with("/converse-stream") {
            (200, converse_stream())
        } else {
            (404, b"{}".to_vec())
        }
    })
    .await;
    let provider = BedrockProvider::new(bedrock(&server.base, "us.anthropic.claude-opus-5"))
        .with_options(effort("high"));
    let (sink, seen) = recording_sink();
    let reply = provider
        .complete_messages_streaming(question(), sink)
        .await
        .unwrap();
    assert_eq!(reply.text, "Refunds are reconciled nightly [M1].");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            StreamEvent::Reasoning("Weighing the ".into()),
            StreamEvent::Reasoning("runbook.".into()),
            StreamEvent::Text("Refunds are ".into()),
            StreamEvent::Text("reconciled nightly [M1].".into()),
        ]
    );
    assert_eq!((reply.usage.input, reply.usage.output), (2200, 40));
    assert_eq!(reply.usage.cache_read, 1000);
    let req = server.seen().remove(0);
    assert_eq!(
        req.path,
        "/model/us.anthropic.claude-opus-5/converse-stream"
    );
    // Newer Claude returns empty thinking unless asked for a summary.
    let body = req.json();
    assert_eq!(
        body["additionalModelRequestFields"]["thinking"]["display"], "summarized",
        "{body}"
    );
    assert_eq!(
        body["additionalModelRequestFields"]["thinking"]["type"],
        "adaptive"
    );
}

#[tokio::test]
async fn a_bedrock_stream_error_frame_is_a_named_failure() {
    let server = FakeHttp::start_bytes(|_| {
        let bytes = [
            event(
                "contentBlockDelta",
                json!({"contentBlockIndex": 0, "delta": {"text": "Refunds"}}),
            ),
            frame(
                &[
                    (":exception-type", "throttlingException"),
                    (":content-type", "application/json"),
                    (":message-type", "exception"),
                ],
                &json!({"message": "Too many requests, please wait."}),
            ),
        ]
        .concat();
        (200, bytes)
    })
    .await;
    let provider = BedrockProvider::new(bedrock(&server.base, "us.anthropic.claude-opus-5"));
    let (sink, _) = recording_sink();
    let err = provider
        .complete_messages_streaming(question(), sink)
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("Too many requests"), "{text}");
    assert!(err.retryable(), "a throttle is retried: {text}");
}

#[tokio::test]
async fn bedrock_without_streaming_permission_answers_whole_and_stops_asking() {
    let server = FakeHttp::start(|r| {
        if r.path.ends_with("/converse-stream") {
            (
                403,
                json!({"message": "not authorized to perform: bedrock:InvokeModelWithResponseStream"})
                    .to_string(),
            )
        } else {
            (
                200,
                json!({"output": {"message": {"role": "assistant", "content": [
                        {"reasoningContent": {"reasoningText": {"text": "Checked the page.", "signature": "s"}}},
                        {"text": "Nightly [M1]."}]}},
                       "stopReason": "end_turn",
                       "usage": {"inputTokens": 5, "outputTokens": 3, "totalTokens": 8}})
                .to_string(),
            )
        }
    })
    .await;
    let provider = BedrockProvider::new(bedrock(&server.base, "us.anthropic.claude-opus-5"));
    for round in 0..2 {
        let (sink, seen) = recording_sink();
        let reply = provider
            .complete_messages_streaming(question(), sink)
            .await
            .unwrap();
        assert_eq!(reply.text, "Nightly [M1].");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                StreamEvent::Reasoning("Checked the page.".into()),
                StreamEvent::Text("Nightly [M1].".into()),
            ],
            "round {round}"
        );
    }
    let paths: Vec<String> = server.seen().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths
            .iter()
            .filter(|p| p.ends_with("/converse-stream"))
            .count(),
        1,
        "refused once, not asked again: {paths:?}"
    );
}

#[tokio::test]
async fn bedrock_gpt_streams_through_the_responses_api_with_a_reasoning_summary() {
    let completed = json!({
        "type": "response.completed",
        "response": {"status": "completed", "output": [
            {"type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": "Nightly [M1]."}]}],
            "usage": {"input_tokens": 900, "output_tokens": 12, "total_tokens": 912}}
    });
    let sse = format!(
        "event: response.reasoning_summary_text.delta\ndata: {}\n\n\
         event: response.output_text.delta\ndata: {}\n\n\
         event: response.output_text.delta\ndata: {}\n\n\
         event: response.completed\ndata: {}\n\n",
        json!({"type": "response.reasoning_summary_text.delta", "delta": "Looking at the runbook."}),
        json!({"type": "response.output_text.delta", "delta": "Nightly "}),
        json!({"type": "response.output_text.delta", "delta": "[M1]."}),
        completed,
    );
    let server = FakeHttp::start(move |_| (200, sse.clone())).await;
    let provider = BedrockProvider::new(bedrock(&server.base, "us.openai.gpt-6-sol"))
        .with_options(effort("medium"));
    let (sink, seen) = recording_sink();
    let reply = provider
        .complete_messages_streaming(question(), sink)
        .await
        .unwrap();
    assert_eq!(reply.text, "Nightly [M1].");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            StreamEvent::Reasoning("Looking at the runbook.".into()),
            StreamEvent::Text("Nightly ".into()),
            StreamEvent::Text("[M1].".into()),
        ]
    );
    let req = server.seen().remove(0);
    assert_eq!(req.path, "/openai/v1/responses");
    let body = req.json();
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["reasoning"]["summary"], "auto", "{body}");
    assert_eq!(body["reasoning"]["effort"], "medium");
}

#[tokio::test]
async fn a_refused_reasoning_summary_is_dropped_and_the_effort_kept() {
    let server = FakeHttp::start(|r| {
        if r.body.contains("\"summary\"") {
            (
                400,
                json!({"error": {"message": "Your organization must be verified to generate reasoning summaries."}})
                    .to_string(),
            )
        } else {
            let sse = format!(
                "data: {}\n\ndata: {}\n\n",
                json!({"type": "response.output_text.delta", "delta": "ok"}),
                json!({"type": "response.completed", "response": {"status": "completed",
                    "output": [], "usage": {"input_tokens": 1, "output_tokens": 1}}}),
            );
            (200, sse)
        }
    })
    .await;
    let provider =
        OpenAiCompatProvider::new(openai(&server.base, "gpt-6-luna")).with_options(effort("high"));
    let (sink, _) = recording_sink();
    let reply = provider
        .complete_messages_streaming(question(), sink)
        .await
        .unwrap();
    assert_eq!(reply.text, "ok");
    let bodies: Vec<Value> = server.seen().into_iter().map(|r| r.json()).collect();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert_eq!(bodies[1]["reasoning"]["effort"], "high", "effort kept");
    assert!(bodies[1]["reasoning"].get("summary").is_none());
}

#[tokio::test]
async fn openai_compatible_reasoning_text_is_passed_on() {
    let sse = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Check the \"}}]}\n\n\
               data: {\"choices\":[{\"delta\":{\"reasoning\":\"runbook.\"}}]}\n\n\
               data: {\"choices\":[{\"delta\":{\"content\":\"Nightly.\"}}]}\n\n\
               data: [DONE]\n\n";
    let server = FakeHttp::start(move |_| (200, sse.to_string())).await;
    let (sink, seen) = recording_sink();
    OpenAiCompatProvider::new(openai(&server.base, "deepseek/deepseek-v4.1-flash"))
        .complete_messages_streaming(question(), sink)
        .await
        .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            StreamEvent::Reasoning("Check the ".into()),
            StreamEvent::Reasoning("runbook.".into()),
            StreamEvent::Text("Nightly.".into()),
        ]
    );
}
