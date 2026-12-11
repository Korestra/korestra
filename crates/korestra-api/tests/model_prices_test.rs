// SPDX-License-Identifier: Apache-2.0
//! Where a model's prices come from: the prices per million tokens set for
//! the model, else the provider's model list — four prices, input, output,
//! cache read and cache write.
//!
//! One test: it sets the project's model settings.

#[path = "../../korestra-model/tests/support/fake_http.rs"]
mod fake_http;
#[path = "support/stored_settings.rs"]
mod stored;
use fake_http::FakeHttp;

use korestra_api::llm::{chat_model, extraction_model, LlmSettings, Role};
use korestra_model::ModelPrices;
use serde_json::json;

fn set(k: &str, v: &str) {
    stored::set(k, v);
}

fn close(a: Option<f64>, b: f64) -> bool {
    a.is_some_and(|a| (a - b).abs() < 1e-9)
}

#[tokio::test]
async fn the_owner_s_prices_come_first_then_the_provider_s_list_then_unknown() {
    stored::clear();
    let server = FakeHttp::start(|r| match r.path.as_str() {
        "/v1/models" => (
            200,
            json!({"data": [
                {"id": "cheap", "pricing": {"prompt": "0.000002", "completion": "0.000008",
                  "input_cache_read": "0.0000005", "input_cache_write": "0.0000025"}},
                {"id": "smart", "pricing": {"prompt": "0.000004", "completion": "0.00002",
                  "input_cache_read": "0.0000002"}},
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
    set("LLM_MODEL", "cheap");
    set("LLM_CHAT_MODEL", "smart");

    // Nothing set: the provider's list, per million.
    let (svc, _) = stored::scoped(extraction_model()).await.unwrap().unwrap();
    let (p, source) = svc.prices();
    assert_eq!(source, "provider");
    assert!(close(p.input, 2.0) && close(p.output, 8.0));
    assert!(close(p.cache_read, 0.5) && close(p.cache_write, 2.5));

    // The owner's prices win, field by field; the rest from the list.
    set("LLM_PRICE_INPUT_PER_MTOK", "1");
    set("LLM_PRICE_OUTPUT_PER_MTOK", "3.5");
    set("LLM_PRICE_CACHE_WRITE_PER_MTOK", "1.25");
    let (svc, _) = stored::scoped(extraction_model()).await.unwrap().unwrap();
    let (p, source) = svc.prices();
    assert_eq!(source, "settings");
    assert_eq!(
        p,
        ModelPrices {
            input: Some(1.0),
            output: Some(3.5),
            cache_read: Some(0.5),
            cache_write: Some(1.25),
            cache_write_1h: None,
        }
    );

    // Chat's model is priced by the chat's settings, else its list entry.
    let (svc, settings) = stored::scoped(chat_model(None, None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settings.model, "smart");
    let (p, source) = svc.prices();
    assert_eq!(
        source, "provider",
        "LLM_PRICE_* price LLM_MODEL, not the chat's"
    );
    assert!(close(p.input, 4.0) && close(p.cache_read, 0.2));
    assert_eq!(p.cache_write, None);
    set("LLM_CHAT_PRICE_INPUT_PER_MTOK", "9");
    set("LLM_CHAT_PRICE_OUTPUT_PER_MTOK", "30");
    let (svc, _) = stored::scoped(chat_model(None, None))
        .await
        .unwrap()
        .unwrap();
    let (p, source) = svc.prices();
    assert_eq!(source, "settings");
    assert!(close(p.input, 9.0) && close(p.output, 30.0) && close(p.cache_read, 0.2));

    // A model picked for one message: priced as that model, wherever it is set.
    let (svc, _) = stored::scoped(chat_model(Some("cheap"), None))
        .await
        .unwrap()
        .unwrap();
    assert!(close(svc.prices().0.input, 1.0), "LLM_MODEL's prices");
    let (svc, _) = stored::scoped(chat_model(Some("router"), None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(svc.prices(), (ModelPrices::default(), "unknown"));

    // A price that is not a number is refused, naming the variable.
    set("LLM_PRICE_CACHE_READ_PER_MTOK", "cheap");
    let err = stored::scoped(async { LlmSettings::from_env(Role::Extraction) })
        .await
        .unwrap_err();
    assert!(err.contains("LLM_PRICE_CACHE_READ_PER_MTOK"), "{err}");
}
