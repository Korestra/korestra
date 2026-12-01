// SPDX-License-Identifier: Apache-2.0
//! A model's cost from LiteLLM's price list:
//! the owner's prices
//! first, then the provider's model list, then LiteLLM's — field by field — for
//! chat, for agent runs, and for the chat screen's model picker.
//!
//! One test: it sets the project's model and the process's price list,
//! which this binary keeps to itself.

#[path = "../../korestra-model/tests/support/fake_http.rs"]
mod fake_http;
#[path = "support/stored_settings.rs"]
mod stored;
use fake_http::FakeHttp;

use korestra_api::llm::{chat_model, chat_models, extraction_model};
use korestra_api::price_book::{self, PriceStore};
use serde_json::json;

const LIST: &str = r#"{
  "us.anthropic.claude-sonnet-4-5-20250929-v1:0": {"cache_creation_input_token_cost": 4.125e-06, "cache_read_input_token_cost": 3.3e-07, "input_cost_per_token": 3.3e-06, "litellm_provider": "bedrock_converse", "mode": "chat", "output_cost_per_token": 1.65e-05},
  "claude-sonnet-4-5": {"cache_creation_input_token_cost": 3.75e-06, "cache_read_input_token_cost": 3e-07, "input_cost_per_token": 3e-06, "litellm_provider": "anthropic", "mode": "chat", "output_cost_per_token": 1.5e-05},
  "deepseek/deepseek-chat": {"cache_creation_input_token_cost": 0.0, "cache_read_input_token_cost": 2.8e-08, "input_cost_per_token": 2.8e-07, "litellm_provider": "deepseek", "mode": "chat", "output_cost_per_token": 4.2e-07}
}"#;

fn set(k: &str, v: &str) {
    stored::set(k, v);
}

fn close(a: Option<f64>, b: f64) -> bool {
    a.is_some_and(|a| (a - b).abs() < 1e-9)
}

#[tokio::test]
async fn the_price_list_fills_what_the_provider_does_not_say() {
    for (k, _) in std::env::vars() {
        if k.starts_with("KORESTRA_PRICE") {
            std::env::remove_var(k);
        }
    }
    let dir = std::env::temp_dir().join(format!("korestra-litellm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let list = dir.join("list.json");
    std::fs::write(&list, LIST).unwrap();

    // 1. The store: a file or URL is read, saved beside the data, and read again.
    let saved = dir.join("saved").join("model-prices.json");
    let store = PriceStore::new();
    assert_eq!(store.refresh(list.to_str().unwrap(), &saved).await, Ok(3));
    assert!(
        saved.is_file(),
        "the list is kept for a restart without a network"
    );
    let again = PriceStore::new();
    assert_eq!(again.load_saved(&saved), Ok(3));
    assert!(again.status().is_some());
    // A list that cannot be read changes nothing.
    let bad = dir.join("bad.json");
    std::fs::write(&bad, "<html>rate limited</html>").unwrap();
    assert!(store.refresh(bad.to_str().unwrap(), &saved).await.is_err());
    assert_eq!(store.status().unwrap().models, 3, "the earlier list stays");
    assert!(store
        .refresh(dir.join("missing.json").to_str().unwrap(), &saved)
        .await
        .is_err());

    // 2. The process's list, as `korestra serve` loads it.
    assert_eq!(
        price_book::store()
            .refresh(list.to_str().unwrap(), &saved)
            .await,
        Ok(3)
    );

    let server = FakeHttp::start(|r| match r.path.as_str() {
        "/v1/models" => (
            200,
            json!({"data": [
                // No price at all: LiteLLM's.
                {"id": "deepseek/deepseek-chat"},
                // The provider says input and output only: its prices stand,
                // the rest is LiteLLM's.
                {"id": "anthropic/claude-sonnet-4.5",
                 "pricing": {"prompt": "0.000004", "completion": "0.00002"}},
                // "Varies" and not in LiteLLM's list: unknown.
                {"id": "router", "pricing": {"prompt": "-1", "completion": "-1"}}
            ]})
            .to_string(),
        ),
        _ => (404, "{}".into()),
    })
    .await;
    set("LLM_PROVIDER", "openai");
    set("LLM_BASE_URL", &format!("{}/v1", server.base));
    set("LLM_API_KEY", "k");
    set("LLM_MODEL", "deepseek/deepseek-chat");
    set("LLM_CHAT_MODEL", "anthropic/claude-sonnet-4.5");

    // An agent run's model: not priced by the provider, so by the list.
    let (svc, _) = stored::scoped(extraction_model()).await.unwrap().unwrap();
    let (p, source) = svc.prices();
    assert_eq!(source, "litellm");
    assert!(close(p.input, 0.28) && close(p.output, 0.42), "{p:?}");
    assert!(close(p.cache_read, 0.028) && close(p.cache_write, 0.0));

    // Chat: the provider's own input/output, the cache prices from the list.
    let (svc, _) = stored::scoped(chat_model(None, None))
        .await
        .unwrap()
        .unwrap();
    let (p, source) = svc.prices();
    assert_eq!(source, "provider");
    assert!(close(p.input, 4.0) && close(p.output, 20.0), "{p:?}");
    assert!(
        close(p.cache_read, 0.3) && close(p.cache_write, 3.75),
        "{p:?}"
    );

    // A model picked for one message that nothing prices stays unknown.
    let (svc, _) = stored::scoped(chat_model(Some("router"), None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(svc.prices().1, "unknown");

    // The model picker shows the same prices.
    let offered = stored::scoped(chat_models()).await;
    let price_of = |id: &str| offered.models.iter().find(|m| m.id == id).unwrap().prices;
    assert!(close(price_of("deepseek/deepseek-chat").input, 0.28));
    assert!(close(
        price_of("anthropic/claude-sonnet-4.5").cache_write,
        3.75
    ));
    assert!(price_of("router").is_empty());

    // The owner's own prices still win, field by field.
    set("LLM_PRICE_INPUT_PER_MTOK", "1");
    let (svc, _) = stored::scoped(extraction_model()).await.unwrap().unwrap();
    let (p, source) = svc.prices();
    assert_eq!(source, "settings");
    assert!(close(p.input, 1.0) && close(p.output, 0.42), "{p:?}");

    // Amazon Bedrock lists no prices: the list's Bedrock entry prices a profile.
    for k in ["LLM_PRICE_INPUT_PER_MTOK", "LLM_BASE_URL", "LLM_API_KEY"] {
        stored::remove(k);
    }
    set("LLM_PROVIDER", "bedrock");
    set("AWS_BEARER_TOKEN_BEDROCK", "bedrock-test-key");
    set("BEDROCK_ENDPOINT", &server.base);
    set("BEDROCK_CONTROL_ENDPOINT", &server.base);
    set("LLM_MODEL", "us.anthropic.claude-sonnet-4-5-20250929-v1:0");
    let (svc, _) = stored::scoped(extraction_model()).await.unwrap().unwrap();
    let (p, source) = svc.prices();
    assert_eq!(source, "litellm");
    assert!(close(p.input, 3.3) && close(p.output, 16.5), "{p:?}");
    assert!(
        close(p.cache_read, 0.33) && close(p.cache_write, 4.125),
        "{p:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
