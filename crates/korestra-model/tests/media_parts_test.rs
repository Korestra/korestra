// SPDX-License-Identifier: Apache-2.0
//! Files a chat message carries reach the model as parts of the message:
//! Chat
//! Completions `image_url` / `input_audio` / `video_url` / `file`, the
//! Responses API `input_image` / `input_file`, Bedrock Converse `image` /
//! `video` / `document`; a kind an API cannot carry becomes a line of text
//! saying so. Which kinds a model takes comes from the provider's list
//! (`architecture.input_modalities`) or LiteLLM's `supports_*` flags.
//!
//! Driven against a loopback replay of the documented request shapes.

#[path = "support/fake_http.rs"]
mod fake_http;
use fake_http::FakeHttp;

use std::time::Duration;

use korestra_model::bedrock::{BedrockConfig, BedrockProvider};
use korestra_model::litellm::{PriceBook, PriceHint};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{AgentMessage, MediaKind, MediaPart, Provider};
use serde_json::{json, Value};

fn part(kind: MediaKind, media_type: &str, name: &str) -> MediaPart {
    MediaPart {
        kind,
        media_type: media_type.into(),
        name: name.into(),
        data: "QUJD".into(),
    }
}

fn with_files() -> Vec<AgentMessage> {
    vec![
        AgentMessage {
            role: "system".into(),
            content: "rules".into(),
            parts: vec![],
        },
        AgentMessage {
            role: "user".into(),
            content: "What is in these?".into(),
            parts: vec![
                part(MediaKind::Image, "image/png", "chart.png"),
                part(MediaKind::Audio, "audio/mpeg", "meeting.mp3"),
                part(MediaKind::Video, "video/mp4", "demo.mp4"),
                part(MediaKind::Pdf, "application/pdf", "scan.pdf"),
            ],
        },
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

fn chat_ok() -> String {
    json!({"choices": [{"message": {"role": "assistant", "content": "ok"}}],
           "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}})
    .to_string()
}

fn responses_ok() -> String {
    json!({"status": "completed", "output": [{"type": "message", "role": "assistant",
           "content": [{"type": "output_text", "text": "ok"}]}],
           "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4}})
    .to_string()
}

fn converse_ok() -> String {
    json!({"output": {"message": {"role": "assistant", "content": [{"text": "ok"}]}},
           "stopReason": "end_turn",
           "usage": {"inputTokens": 11, "outputTokens": 7, "totalTokens": 18}})
    .to_string()
}

#[tokio::test]
async fn chat_completions_carry_images_audio_video_and_pdfs_as_parts() {
    let server = FakeHttp::start(|_| (200, chat_ok())).await;
    OpenAiCompatProvider::new(openai(&server.base, "google/gemini-3.5-flash"))
        .complete_messages(with_files())
        .await
        .unwrap();
    let body = server.seen().remove(0).json();
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": "rules"})
    );
    assert_eq!(
        body["messages"][1]["content"],
        json!([
            {"type": "text", "text": "What is in these?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}},
            {"type": "input_audio", "input_audio": {"data": "QUJD", "format": "mp3"}},
            {"type": "video_url", "video_url": {"url": "data:video/mp4;base64,QUJD"}},
            {"type": "file", "file": {"filename": "scan.pdf",
                                      "file_data": "data:application/pdf;base64,QUJD"}}
        ])
    );

    // Claude's cache mark stays on the text part.
    let server = FakeHttp::start(|_| (200, chat_ok())).await;
    let mut messages = with_files();
    messages[1].parts.truncate(1);
    messages.push(AgentMessage {
        role: "assistant".into(),
        content: "a".into(),
        parts: vec![],
    });
    messages.push(AgentMessage {
        role: "user".into(),
        content: "and now?".into(),
        parts: vec![],
    });
    OpenAiCompatProvider::new(openai(&server.base, "anthropic/claude-sonnet-5"))
        .complete_messages(messages)
        .await
        .unwrap();
    let body = server.seen().remove(0).json();
    assert_eq!(
        body["messages"][1]["content"],
        json!([
            {"type": "text", "text": "What is in these?",
             "cache_control": {"type": "ephemeral", "ttl": "1h"}},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}
        ])
    );
}

#[tokio::test]
async fn the_responses_api_carries_images_and_pdfs_and_says_what_it_cannot() {
    let server = FakeHttp::start(|_| (200, responses_ok())).await;
    OpenAiCompatProvider::new(openai(&server.base, "openai/gpt-5.5"))
        .complete_messages(with_files())
        .await
        .unwrap();
    let body = server.seen().remove(0).json();
    let user = &body["input"][1];
    assert_eq!(user["role"], "user");
    let content = user["content"].as_array().unwrap();
    assert_eq!(
        content[0],
        json!({"type": "input_text", "text": "What is in these?"})
    );
    assert!(content.contains(&json!({"type": "input_image",
                                     "image_url": "data:image/png;base64,QUJD"})));
    assert!(
        content.contains(&json!({"type": "input_file", "filename": "scan.pdf",
                                     "file_data": "data:application/pdf;base64,QUJD"}))
    );
    let said: Vec<&str> = content.iter().filter_map(|c| c["text"].as_str()).collect();
    assert!(
        said.iter()
            .any(|t| t.contains("meeting.mp3") && t.contains("not sent")),
        "{content:?}"
    );
    assert!(said.iter().any(|t| t.contains("demo.mp4")), "{content:?}");
}

#[tokio::test]
async fn bedrock_converse_carries_image_video_and_document_blocks() {
    let server = FakeHttp::start(|_| (200, converse_ok())).await;
    let provider = BedrockProvider::new(BedrockConfig {
        region: "us-east-1".into(),
        api_key: "bedrock-test-key".into(),
        model: "amazon.nova-pro-v1:0".into(),
        timeout: Duration::from_secs(5),
        runtime_endpoint: Some(server.base.clone()),
        control_endpoint: Some(server.base.clone()),
        mantle_endpoint: None,
    });
    provider.complete_messages(with_files()).await.unwrap();
    let body = server.seen().remove(0).json();
    let content = body["messages"][0]["content"].as_array().unwrap().clone();
    assert_eq!(content[0], json!({"text": "What is in these?"}));
    assert!(content.contains(&json!({"image": {"format": "png", "source": {"bytes": "QUJD"}}})));
    assert!(content.contains(&json!({"video": {"format": "mp4", "source": {"bytes": "QUJD"}}})));
    assert!(content.contains(
        &json!({"document": {"format": "pdf", "name": "scan", "source": {"bytes": "QUJD"}}})
    ));
    assert!(
        content.iter().any(|c| c["text"]
            .as_str()
            .is_some_and(|t| t.contains("meeting.mp3"))),
        "audio is said, not sent: {content:?}"
    );
}

#[tokio::test]
async fn a_provider_without_parts_is_told_the_files_by_name() {
    struct Flat(std::sync::Mutex<String>);
    #[async_trait::async_trait]
    impl Provider for Flat {
        fn model_id(&self) -> String {
            "flat".into()
        }
        async fn complete(
            &self,
            prompt: String,
        ) -> Result<korestra_model::ProviderResponse, korestra_model::ProviderFailure> {
            *self.0.lock().unwrap() = prompt;
            Ok(korestra_model::ProviderResponse {
                text: "ok".into(),
                cost_micros: 0,
                total_tokens: None,
                usage: Default::default(),
            })
        }
    }
    let flat = Flat(Default::default());
    flat.complete_messages(with_files()).await.unwrap();
    let prompt = flat.0.lock().unwrap().clone();
    assert!(
        prompt.contains("[attached image: chart.png (image/png)]"),
        "{prompt}"
    );
    assert!(prompt.contains("[attached audio: meeting.mp3 (audio/mpeg)]"));
}

#[test]
fn media_parts_count_toward_the_context_estimate() {
    let m = &with_files()[1];
    assert!(m.estimated_tokens() > korestra_model::estimate_tokens(&m.content) + 1_000);
}

#[test]
fn litellm_says_which_kinds_of_files_a_model_takes() {
    let book = PriceBook::parse(
        r#"{
        "gpt-4o": {"input_cost_per_token": 2.5e-06, "output_cost_per_token": 1e-05, "litellm_provider": "openai", "mode": "chat",
                   "supports_vision": true, "supports_pdf_input": true, "supports_audio_input": false},
        "gemini/gemini-2.5-flash": {"input_cost_per_token": 3e-07, "output_cost_per_token": 2.5e-06, "litellm_provider": "gemini", "mode": "chat",
                   "supports_vision": true, "supports_audio_input": true, "supports_video_input": true, "supports_pdf_input": true},
        "deepseek/deepseek-chat": {"input_cost_per_token": 2.8e-07, "output_cost_per_token": 4.2e-07, "litellm_provider": "deepseek", "mode": "chat"}
    }"#,
    )
    .unwrap();
    let m = book
        .lookup("openai/gpt-4o", PriceHint::OpenAiCompatible)
        .unwrap();
    assert_eq!(m.media.image, Some(true));
    assert_eq!(m.media.pdf, Some(true));
    assert_eq!(m.media.audio, Some(false));
    assert_eq!(m.media.video, None);
    let g = book
        .lookup("google/gemini-2.5-flash", PriceHint::OpenAiCompatible)
        .unwrap();
    assert_eq!(g.media.video, Some(true));
    let d = book
        .lookup("deepseek/deepseek-chat", PriceHint::OpenAiCompatible)
        .unwrap();
    assert_eq!(d.media.image, None, "unknown stays unknown");
}

#[tokio::test]
async fn the_provider_list_says_which_kinds_of_files_a_model_takes() {
    let server = FakeHttp::start(|_| {
        (
            200,
            json!({"data": [
                {"id": "google/gemini-3.5-flash", "architecture": {
                    "input_modalities": ["text", "image", "video", "file", "audio", "pdf"],
                    "output_modalities": ["text"]}},
                {"id": "deepseek/deepseek-v4.1-flash", "architecture": {
                    "input_modalities": ["text"], "output_modalities": ["text"]}},
                {"id": "google/gemini-3-pro-image", "architecture": {
                    "input_modalities": ["image", "text"], "output_modalities": ["image", "text"]}},
                {"id": "google/lyria-3-pro-preview", "architecture": {
                    "input_modalities": ["text", "image"], "output_modalities": ["text", "audio"]}},
                {"id": "acme/image-only", "architecture": {
                    "input_modalities": ["text"], "output_modalities": ["image"]}},
                {"id": "plain-model"}
            ]})
            .to_string(),
        )
    })
    .await;
    let models = korestra_model::catalog::list_openai(
        &format!("{}/v1", server.base),
        "k",
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    let input =
        |id: &str| -> Value { json!(models.iter().find(|m| m.id == id).unwrap().input_modalities) };
    assert_eq!(
        input("google/gemini-3.5-flash"),
        json!(["text", "image", "video", "file", "audio", "pdf"])
    );
    assert_eq!(input("deepseek/deepseek-v4.1-flash"), json!(["text"]));
    assert_eq!(input("plain-model"), json!([]), "unknown: nothing said");
    let g = models
        .iter()
        .find(|m| m.id == "google/gemini-3.5-flash")
        .unwrap();
    assert!(g.output_text_only);
    // What may answer a chat: a model that writes text — and may also draw
    // images or video — never one that writes music or speech, nor one that
    // writes no text (the owner's picker listed 396 models, music among
    // them). A list that does not say keeps the model.
    let chat = |id: &str| models.iter().find(|m| m.id == id).unwrap().writes_text();
    assert!(chat("google/gemini-3.5-flash"));
    assert!(chat("google/gemini-3-pro-image"));
    assert!(!chat("google/lyria-3-pro-preview"));
    assert!(!chat("acme/image-only"));
    assert!(chat("plain-model"));
}

/// A gateway (live): `input_audio` and `video_url`
/// parts → 400 "Invalid input"; the same audio and video as `file` parts are
/// read. Asked again with `file` parts, and the endpoint remembered.
#[tokio::test]
async fn an_endpoint_that_refuses_audio_and_video_parts_gets_them_as_files() {
    let server = FakeHttp::start(|r| {
        if r.body.contains("input_audio") || r.body.contains("video_url") {
            (
                400,
                json!({"error": {"message": "Invalid input", "type": "invalid_request_error",
                                 "param": "messages.0.content"}})
                .to_string(),
            )
        } else {
            (200, chat_ok())
        }
    })
    .await;
    let provider = OpenAiCompatProvider::new(openai(&server.base, "google/gemini-2.5-flash-lite"));
    provider.complete_messages(with_files()).await.unwrap();
    let seen = server.seen();
    assert_eq!(seen.len(), 2, "asked again once");
    let content = seen[1].json()["messages"][1]["content"].clone();
    assert_eq!(
        content[2],
        json!({"type": "file", "file": {"filename": "meeting.mp3",
                                        "file_data": "data:audio/mpeg;base64,QUJD"}})
    );
    assert_eq!(
        content[3],
        json!({"type": "file", "file": {"filename": "demo.mp4",
                                        "file_data": "data:video/mp4;base64,QUJD"}})
    );
    assert_eq!(content[1]["type"], "image_url", "images stay image parts");
    // The next connection to the same endpoint sends files at once.
    OpenAiCompatProvider::new(openai(&server.base, "google/gemini-2.5-flash-lite"))
        .complete_messages(with_files())
        .await
        .unwrap();
    assert_eq!(server.seen().len(), 3, "no refused attempt the second time");
}
