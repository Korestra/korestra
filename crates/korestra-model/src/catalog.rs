// SPDX-License-Identifier: Apache-2.0
//! What models a provider offers.
//!
//! * OpenAI-compatible: `GET {base}/models`.
//! * Bedrock: `ListFoundationModels` (text output, active, on-demand) and
//!   system-defined `ListInferenceProfiles` — the profile ids are what newer
//!   models must be invoked with.

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::bedrock::{
    base_model_id, efforts_for, encode_segment, BedrockConfig, DEFAULT_CONTEXT_TOKENS,
};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelInfo {
    pub id: String,
    pub label: Option<String>,
    /// Context window in tokens, when the provider or its documentation says.
    pub context_tokens: Option<u32>,
    /// Efforts that mean something for this model; empty when unknown.
    pub efforts: Vec<String>,
    /// US dollars per million tokens, as the list gives them (none on Bedrock).
    pub prices: crate::ModelPrices,
    /// What the model takes as input, as the list says (`text`, `image`,
    /// `audio`, `video`, `file`, `pdf`); empty when it does not say.
    #[serde(default)]
    pub input_modalities: Vec<String>,
    /// The list says the model writes text only (no images or audio).
    #[serde(default)]
    pub output_text_only: bool,
    /// What the model writes, as the list says; empty when it does not say.
    #[serde(default)]
    pub output_modalities: Vec<String>,
    /// The most the model writes in one reply, when the list (or its maker's
    /// documentation) says.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
}

impl ModelInfo {
    /// May answer a chat: it writes text, and besides text at most images or
    /// video (never music, speech, or embedding-only models). A list that does
    /// not say keeps non-embedding models.
    pub fn writes_text(&self) -> bool {
        if self.output_modalities.is_empty() {
            return !crate::embeddings::is_embedding_model_id(&self.id, self.label.as_deref());
        }
        self.output_modalities.iter().any(|m| m == "text")
            && self
                .output_modalities
                .iter()
                .all(|m| matches!(m.as_str(), "text" | "image" | "video"))
    }
}

fn client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

async fn get_json(http: &reqwest::Client, url: &str, key: &str) -> Result<Value, String> {
    let response = http
        .get(url)
        .header("Authorization", format!("Bearer {key}"))
        .send()
        .await
        .map_err(|e| crate::openai::transport_failure(e).to_string())?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(crate::ProviderFailure::from_http(status.as_u16(), &text).to_string());
    }
    serde_json::from_str(&text).map_err(|e| format!("unreadable model list: {e}"))
}

/// Efforts an OpenAI-compatible endpoint is generally asked for; whether a
/// given model honours them is the endpoint's business.
pub const OPENAI_EFFORTS: [&str; 4] = ["none", "low", "medium", "high"];

/// `architecture.input_modalities` (OpenRouter-style lists) or a top-level
/// `input_modalities`, lower case; empty when the list does not say.
fn modalities(m: &Value, field: &str) -> Vec<String> {
    m.get("architecture")
        .and_then(|a| a.get(field))
        .or_else(|| m.get(field))
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_lowercase))
                .collect()
        })
        .unwrap_or_default()
}

pub async fn list_openai(
    base_url: &str,
    api_key: &str,
    timeout: Duration,
) -> Result<Vec<ModelInfo>, String> {
    let http = client(timeout)?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let body = get_json(&http, &url, api_key).await?;
    let items = body
        .get("data")
        .and_then(|d| d.as_array())
        .or_else(|| body.as_array())
        .ok_or("the model list has no `data` array")?;
    Ok(items
        .iter()
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?.to_string();
            let label = ["label", "name", "display_name"]
                .iter()
                .find_map(|k| m.get(*k).and_then(|v| v.as_str()))
                .filter(|l| !l.trim().is_empty() && *l != id)
                .map(str::to_string);
            let top = m.get("top_provider");
            let number = |v: Option<&Value>| {
                v.and_then(|v| v.as_u64())
                    .map(|n| n.min(u32::MAX as u64) as u32)
            };
            let context_tokens = [
                "context_length",
                "context_window",
                "max_model_len",
                "max_context_length",
            ]
            .iter()
            .find_map(|k| number(m.get(*k)))
            .or_else(|| number(top.and_then(|t| t.get("context_length"))));
            // OpenRouter-style lists say the most a model writes.
            let max_output_tokens = number(top.and_then(|t| t.get("max_completion_tokens")))
                .or_else(|| number(m.get("max_completion_tokens")))
                .or_else(|| number(m.get("max_output_tokens")))
                .filter(|n| *n > 0);
            // A list that names the parameters a model takes says whether it
            // reasons at all; one that does not keeps the usual efforts.
            let reasons = m
                .get("supported_parameters")
                .and_then(|p| p.as_array())
                .is_none_or(|p| {
                    p.iter()
                        .any(|x| x == "reasoning" || x == "reasoning_effort")
                });
            Some(ModelInfo {
                id,
                label,
                context_tokens,
                max_output_tokens,
                efforts: if reasons {
                    OPENAI_EFFORTS.iter().map(|e| e.to_string()).collect()
                } else {
                    Vec::new()
                },
                prices: crate::ModelPrices::from_openai_pricing(m.get("pricing")),
                input_modalities: modalities(m, "input_modalities"),
                output_text_only: modalities(m, "output_modalities") == ["text"],
                output_modalities: modalities(m, "output_modalities"),
            })
        })
        .collect())
}

pub async fn list_bedrock(config: &BedrockConfig) -> Result<Vec<ModelInfo>, String> {
    let http = client(config.timeout)?;
    let base = config.control_base();
    let models = get_json(
        &http,
        &format!("{base}/foundation-models?byOutputModality=TEXT"),
        &config.api_key,
    )
    .await?;
    let summaries = models
        .get("modelSummaries")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default();
    let text_active = |m: &Value| {
        let text = m
            .get("outputModalities")
            .and_then(|o| o.as_array())
            .is_none_or(|o| o.iter().any(|x| x == "TEXT"));
        let active = m
            .pointer("/modelLifecycle/status")
            .and_then(|s| s.as_str())
            .is_none_or(|s| s == "ACTIVE");
        text && active
    };
    let label_of = |m: &Value| {
        let name = m.get("modelName").and_then(|v| v.as_str()).unwrap_or("");
        let provider = m.get("providerName").and_then(|v| v.as_str()).unwrap_or("");
        match (provider.is_empty(), name.is_empty()) {
            (_, true) => None,
            (true, false) => Some(name.to_string()),
            (false, false) => Some(format!("{name} ({provider})")),
        }
    };
    let known: std::collections::BTreeMap<String, bool> = summaries
        .iter()
        .filter_map(|m| {
            let id = m.get("modelId")?.as_str()?.to_ascii_lowercase();
            Some((id, text_active(m)))
        })
        .collect();

    let mut out = Vec::new();
    // Inference profiles first: newer models are invoked only through them.
    let mut token: Option<String> = None;
    for _ in 0..5 {
        let mut url = format!("{base}/inference-profiles?type=SYSTEM_DEFINED&maxResults=1000");
        if let Some(t) = &token {
            url.push_str(&format!("&nextToken={}", encode_segment(t)));
        }
        let page = get_json(&http, &url, &config.api_key).await?;
        for p in page
            .get("inferenceProfileSummaries")
            .and_then(|s| s.as_array())
            .into_iter()
            .flatten()
        {
            let Some(id) = p.get("inferenceProfileId").and_then(|v| v.as_str()) else {
                continue;
            };
            if p.get("status")
                .and_then(|s| s.as_str())
                .is_some_and(|s| s != "ACTIVE")
            {
                continue;
            }
            // Keep profiles whose model is a text model (or unknown to the list).
            if known.get(&base_model_id(id)).is_some_and(|ok| !ok) {
                continue;
            }
            out.push(ModelInfo {
                id: id.to_string(),
                label: p
                    .get("inferenceProfileName")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                context_tokens: Some(DEFAULT_CONTEXT_TOKENS),
                max_output_tokens: crate::bedrock::max_output(id),
                efforts: efforts_for(id).into_iter().map(str::to_string).collect(),
                prices: Default::default(),
                input_modalities: vec![],
                output_text_only: false,
                output_modalities: vec![],
            });
        }
        token = page
            .get("nextToken")
            .and_then(|t| t.as_str())
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        if token.is_none() {
            break;
        }
    }
    for m in &summaries {
        let Some(id) = m.get("modelId").and_then(|v| v.as_str()) else {
            continue;
        };
        let on_demand = m
            .get("inferenceTypesSupported")
            .and_then(|t| t.as_array())
            .is_some_and(|t| t.iter().any(|x| x == "ON_DEMAND"));
        if !on_demand || !text_active(m) {
            continue;
        }
        out.push(ModelInfo {
            id: id.to_string(),
            label: label_of(m),
            context_tokens: Some(DEFAULT_CONTEXT_TOKENS),
            max_output_tokens: crate::bedrock::max_output(id),
            efforts: efforts_for(id).into_iter().map(str::to_string).collect(),
            prices: Default::default(),
            // `inputModalities`: TEXT, IMAGE, VIDEO, … as Bedrock lists them.
            input_modalities: m
                .get("inputModalities")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_lowercase))
                        .collect()
                })
                .unwrap_or_default(),
            output_text_only: false,
            output_modalities: vec![],
        });
    }
    Ok(out)
}
