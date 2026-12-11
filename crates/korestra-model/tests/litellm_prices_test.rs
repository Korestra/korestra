// SPDX-License-Identifier: Apache-2.0
//! Model prices from LiteLLM's public price list
//! (`model_prices_and_context_window.json`), matched to each model, so every
//! use of a model — in chat, by an agent, anywhere — has its real cost.
//!
//! The fixture is entries copied from the real file: its keys,
//! its field names, its per-token prices — not a stand-in for the matching,
//! which is what is under test.

use korestra_model::litellm::{PriceBook, PriceHint};

const LIST: &str = r#"{
  "sample_spec": {"input_cost_per_token": 0.0, "litellm_provider": "one of https://docs.litellm.ai/docs/providers", "mode": "one of: chat, embedding"},
  "us.anthropic.claude-sonnet-4-5-20250929-v1:0": {"cache_creation_input_token_cost": 4.125e-06, "cache_read_input_token_cost": 3.3e-07, "input_cost_per_token": 3.3e-06, "litellm_provider": "bedrock_converse", "max_input_tokens": 200000, "mode": "chat", "output_cost_per_token": 1.65e-05},
  "global.anthropic.claude-sonnet-4-5-20250929-v1:0": {"cache_creation_input_token_cost": 3.75e-06, "cache_read_input_token_cost": 3e-07, "input_cost_per_token": 3e-06, "litellm_provider": "bedrock_converse", "mode": "chat", "output_cost_per_token": 1.5e-05},
  "anthropic.claude-sonnet-4-5-20250929-v1:0": {"cache_creation_input_token_cost": 3.75e-06, "cache_read_input_token_cost": 3e-07, "input_cost_per_token": 3e-06, "litellm_provider": "bedrock_converse", "mode": "chat", "output_cost_per_token": 1.5e-05},
  "claude-sonnet-4-5": {"cache_creation_input_token_cost": 3.75e-06, "cache_read_input_token_cost": 3e-07, "input_cost_per_token": 3e-06, "litellm_provider": "anthropic", "mode": "chat", "output_cost_per_token": 1.5e-05},
  "openrouter/anthropic/claude-sonnet-4.5": {"cache_creation_input_token_cost": 3.75e-06, "cache_read_input_token_cost": 3e-07, "input_cost_per_token": 3e-06, "litellm_provider": "openrouter", "mode": "chat", "output_cost_per_token": 1.5e-05},
  "gpt-5.4": {"cache_read_input_token_cost": 2.5e-07, "input_cost_per_token": 2.5e-06, "litellm_provider": "openai", "mode": "chat", "output_cost_per_token": 1.5e-05},
  "gpt-5.4-mini": {"cache_read_input_token_cost": 7.5e-08, "input_cost_per_token": 7.5e-07, "litellm_provider": "openai", "mode": "chat", "output_cost_per_token": 4.5e-06},
  "azure/gpt-5.4": {"cache_read_input_token_cost": 2.5e-07, "input_cost_per_token": 2.6e-06, "litellm_provider": "azure", "mode": "chat", "output_cost_per_token": 1.5e-05},
  "openrouter/openai/gpt-5.4": {"cache_read_input_token_cost": 2.5e-07, "input_cost_per_token": 2.7e-06, "litellm_provider": "openrouter", "mode": "chat", "output_cost_per_token": 1.5e-05},
  "bedrock_mantle/openai.gpt-5.4": {"input_cost_per_token": 2.75e-06, "cache_read_input_token_cost": 2.75e-07, "output_cost_per_token": 1.65e-05, "litellm_provider": "bedrock_mantle", "mode": "responses"},
  "bedrock_mantle/us-gov-west-1/openai.gpt-5.4": {"input_cost_per_token": 3.3e-06, "output_cost_per_token": 1.98e-05, "litellm_provider": "bedrock_mantle", "mode": "responses"},
  "deepseek/deepseek-chat": {"cache_creation_input_token_cost": 0.0, "cache_read_input_token_cost": 2.8e-08, "input_cost_per_token": 2.8e-07, "litellm_provider": "deepseek", "mode": "chat", "output_cost_per_token": 4.2e-07},
  "deepseek-v3-2-251201": {"input_cost_per_token": 0.0, "litellm_provider": "volcengine", "mode": "chat", "output_cost_per_token": 0.0},
  "openai.gpt-oss-120b-1:0": {"input_cost_per_token": 1.5e-07, "litellm_provider": "bedrock_converse", "mode": "chat", "output_cost_per_token": 6e-07},
  "text-embedding-3-small": {"input_cost_per_token": 2e-08, "litellm_provider": "openai", "mode": "embedding", "output_cost_per_token": 0.0},
  "dall-e-3": {"litellm_provider": "openai", "mode": "image_generation", "output_cost_per_image": 0.04}
}"#;

fn book() -> PriceBook {
    PriceBook::parse(LIST).expect("the list parses")
}

fn near(a: Option<f64>, b: f64) -> bool {
    a.is_some_and(|a| (a - b).abs() < 1e-9)
}

#[test]
fn only_priced_text_models_are_kept() {
    // sample_spec, the embedding model, the image model and the all-zero
    // placeholder are not models a chat or an agent run could be priced by.
    assert_eq!(book().len(), 13);
    assert!(book()
        .lookup("dall-e-3", PriceHint::OpenAiCompatible)
        .is_none());
    assert!(book()
        .lookup("text-embedding-3-small", PriceHint::OpenAiCompatible)
        .is_none());
    let emb = book()
        .lookup_embedding("text-embedding-3-small", PriceHint::OpenAiCompatible)
        .expect("embedding price is indexed separately");
    assert!(near(emb.prices.input, 0.02));
    assert!(book()
        .lookup("deepseek-v3-2-251201", PriceHint::OpenAiCompatible)
        .is_none());
}

#[test]
fn a_bedrock_profile_id_is_priced_by_its_own_entry_regional_premium_included() {
    let hit = book()
        .lookup(
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
            PriceHint::Bedrock,
        )
        .expect("listed");
    assert_eq!(hit.key, "us.anthropic.claude-sonnet-4-5-20250929-v1:0");
    // Per million tokens: the list's per-token price × 1 000 000, all four.
    assert!(near(hit.prices.input, 3.3), "{:?}", hit.prices);
    assert!(near(hit.prices.output, 16.5));
    assert!(near(hit.prices.cache_read, 0.33));
    assert!(near(hit.prices.cache_write, 4.125));
}

#[test]
fn a_profile_the_list_lacks_is_priced_as_its_base_model() {
    let hit = book()
        .lookup(
            "apac.anthropic.claude-sonnet-4-5-20250929-v1:0",
            PriceHint::Bedrock,
        )
        .expect("the base model is listed");
    assert_eq!(hit.key, "anthropic.claude-sonnet-4-5-20250929-v1:0");
    assert!(near(hit.prices.input, 3.0));
}

#[test]
fn a_gateways_vendor_slash_model_id_finds_the_vendors_own_price() {
    // Dots and dashes differ between gateways and the list: 4.5 / 4-5.
    let hit = book()
        .lookup("anthropic/claude-sonnet-4.5", PriceHint::OpenAiCompatible)
        .expect("listed");
    assert_eq!(
        hit.key, "claude-sonnet-4-5",
        "the vendor's own, not a reseller's"
    );
    assert!(near(hit.prices.output, 15.0));

    let hit = book()
        .lookup("deepseek/deepseek-chat", PriceHint::OpenAiCompatible)
        .expect("listed");
    assert_eq!(hit.key, "deepseek/deepseek-chat");
    assert!(near(hit.prices.input, 0.28));
    assert!(
        near(hit.prices.cache_write, 0.0),
        "a free cache write is a price"
    );
}

#[test]
fn the_endpoints_own_family_is_preferred_among_many_sellers_of_a_model() {
    let direct = book()
        .lookup("gpt-5.4", PriceHint::OpenAiCompatible)
        .expect("listed");
    assert_eq!(
        direct.key, "gpt-5.4",
        "OpenAI's own, not Azure's or OpenRouter's"
    );

    let bedrock = book()
        .lookup("openai.gpt-5.4", PriceHint::Bedrock)
        .expect("listed");
    assert_eq!(
        bedrock.key, "bedrock_mantle/openai.gpt-5.4",
        "Bedrock's, not a GovCloud region's and not OpenAI's"
    );
    assert!(near(bedrock.prices.input, 2.75));
}

#[test]
fn a_model_is_never_priced_as_a_different_one() {
    // `gpt-5` is not listed; `gpt-5.4` and `gpt-5.4-mini` are other models.
    assert!(book()
        .lookup("gpt-5", PriceHint::OpenAiCompatible)
        .is_none());
    assert!(book()
        .lookup("gpt-5.4-nano", PriceHint::OpenAiCompatible)
        .is_none());
    assert!(book()
        .lookup("some-unlisted-model", PriceHint::Bedrock)
        .is_none());
}

#[test]
fn a_list_that_is_not_a_price_list_is_refused() {
    assert!(PriceBook::parse("<html>rate limited</html>").is_err());
    assert!(PriceBook::parse("[1, 2]").is_err());
    assert!(
        PriceBook::parse("{}").is_err(),
        "a list with no priced model is no list"
    );
}

#[test]
fn a_bedrock_style_id_is_priced_by_bedrock_even_behind_an_openai_compatible_endpoint() {
    // Custom OpenAI-compatible endpoints often front Bedrock and keep its ids,
    // or a proxy's `bedrock/` prefix: the price is Bedrock's, not the vendor's.
    let behind_proxy = book()
        .lookup(
            "bedrock/us.anthropic.claude-sonnet-4-5-20250929-v1:0",
            PriceHint::OpenAiCompatible,
        )
        .expect("listed");
    assert_eq!(
        behind_proxy.key,
        "us.anthropic.claude-sonnet-4-5-20250929-v1:0"
    );
    assert!(
        near(behind_proxy.prices.input, 3.3),
        "regional premium kept"
    );

    let gpt = book()
        .lookup("openai.gpt-5.4", PriceHint::OpenAiCompatible)
        .expect("listed");
    assert_eq!(
        gpt.key, "bedrock_mantle/openai.gpt-5.4",
        "not OpenAI's own price"
    );

    // A plain vendor id on an OpenAI-compatible endpoint is still the vendor's.
    let plain = book()
        .lookup("gpt-5.4", PriceHint::OpenAiCompatible)
        .expect("listed");
    assert_eq!(plain.key, "gpt-5.4");
}
