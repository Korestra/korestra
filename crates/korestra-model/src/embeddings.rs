// SPDX-License-Identifier: Apache-2.0
//! Embedding model discovery (strictly embedding models only) and text
//! embedding calls for OpenAI-compatible endpoints and Amazon Bedrock API keys.
//!
//! * OpenAI-compatible:
//!   - List: `GET {base}/models` (plus `GET {base}/embeddings/models` when the
//!     gateway offers a dedicated embedding catalog, e.g. OpenRouter), filtered
//!     strictly to embedding models.
//!   - Embed: `POST {base}/embeddings`.
//! * Amazon Bedrock (API key / bearer token):
//!   - List: `GET {control_base}/foundation-models?byOutputModality=EMBEDDING`,
//!     filtered to active on-demand models with `EMBEDDING` output and `TEXT`
//!     input modalities.
//!   - Embed: `POST {runtime_base}/model/{encoded_id}/invoke` supporting Titan
//!     Embed v1/v2, Cohere Embed v3/v4 (native batching with `search_document`
//!     / `search_query`), Amazon Nova embeddings, and generic fallback.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::bedrock::{base_model_id, encode_segment, BedrockConfig};
use crate::openai::transport_failure;
use crate::ProviderFailure;

/// Why texts are being embedded — asymmetric models (Cohere Embed v3/v4,
/// Amazon Nova Embeddings) produce higher recall when queries and documents
/// declare their role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedPurpose {
    Document,
    Query,
}

/// Endpoint credentials for an embedding call (never logged).
#[derive(Clone)]
pub enum EmbeddingEndpoint {
    OpenAi {
        base_url: String,
        api_key: String,
    },
    Bedrock {
        region: String,
        api_key: String,
        runtime_endpoint: Option<String>,
        control_endpoint: Option<String>,
    },
}

impl std::fmt::Debug for EmbeddingEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EmbeddingEndpoint::OpenAi { base_url, .. } => write!(f, "OpenAi({base_url})"),
            EmbeddingEndpoint::Bedrock { region, .. } => write!(f, "Bedrock({region})"),
        }
    }
}

impl EmbeddingEndpoint {
    pub fn provider(&self) -> &'static str {
        match self {
            EmbeddingEndpoint::OpenAi { .. } => "openai",
            EmbeddingEndpoint::Bedrock { .. } => "bedrock",
        }
    }

    pub fn bedrock_config(&self, model: &str, timeout: Duration) -> Option<BedrockConfig> {
        match self {
            EmbeddingEndpoint::Bedrock {
                region,
                api_key,
                runtime_endpoint,
                control_endpoint,
            } => Some(BedrockConfig {
                region: region.clone(),
                api_key: api_key.clone(),
                model: model.to_string(),
                timeout,
                runtime_endpoint: runtime_endpoint.clone(),
                control_endpoint: control_endpoint.clone(),
                mantle_endpoint: None,
            }),
            EmbeddingEndpoint::OpenAi { .. } => None,
        }
    }
}

/// One embedding model listed by a provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingModelInfo {
    pub id: String,
    pub label: Option<String>,
    pub context_tokens: Option<u32>,
    pub prices: crate::ModelPrices,
    /// Typical or reported output dimension when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<u32>,
}

/// Result of one embedding batch call: unit-normalized vectors matching input order.
#[derive(Debug, Clone)]
pub struct EmbedBatchResult {
    pub vectors: Vec<Vec<f32>>,
    pub dimension: usize,
    pub input_tokens: u64,
}

fn shared_http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .pool_idle_timeout(Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

#[derive(Debug)]
struct EmbedCallError {
    message: String,
    split_hint: bool,
}

impl EmbedCallError {
    fn permanent(message: String) -> Self {
        Self {
            message,
            split_hint: false,
        }
    }
}

fn retry_backoff(attempt: usize, retry_after_secs: Option<u64>) -> Duration {
    #[cfg(test)]
    {
        let _ = (attempt, retry_after_secs);
        Duration::from_millis(20)
    }
    #[cfg(not(test))]
    {
        if let Some(secs) = retry_after_secs {
            return Duration::from_secs(secs.clamp(1, 15));
        }
        let secs = 1u64 << attempt.min(3);
        Duration::from_secs(secs)
    }
}

fn payload_size_hint(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    [
        "too large",
        "too long",
        "too many",
        "payload",
        "maximum",
        "max_tokens",
        "context length",
        "token limit",
        "batch",
        "content length",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

async fn post_json_with_retry(
    http: &reqwest::Client,
    url: &str,
    bearer_key: &str,
    payload: &Value,
    timeout: Duration,
    label: &str,
) -> Result<Value, EmbedCallError> {
    const MAX_ATTEMPTS: usize = 4;
    let mut last_err = EmbedCallError::permanent(format!("{label}: no attempts made"));

    for attempt in 0..MAX_ATTEMPTS {
        let send_res = http
            .post(url)
            .timeout(timeout)
            .header("Authorization", format!("Bearer {bearer_key}"))
            .header("Accept", "application/json")
            .json(payload)
            .send()
            .await;

        let response = match send_res {
            Ok(r) => r,
            Err(e) => {
                last_err = EmbedCallError {
                    message: transport_failure(e).to_string(),
                    split_hint: true,
                };
                if attempt + 1 < MAX_ATTEMPTS {
                    tokio::time::sleep(retry_backoff(attempt, None)).await;
                    continue;
                }
                return Err(last_err);
            }
        };

        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());

        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            let code = status.as_u16();
            let retryable = matches!(code, 408 | 429 | 500 | 502 | 503 | 504);
            let split_hint = retryable || code == 413 || (code == 400 && payload_size_hint(&text));
            last_err = EmbedCallError {
                message: ProviderFailure::from_http(code, &text).to_string(),
                split_hint,
            };
            if retryable && attempt + 1 < MAX_ATTEMPTS {
                tokio::time::sleep(retry_backoff(attempt, retry_after)).await;
                continue;
            }
            return Err(last_err);
        }

        let text = match response.text().await {
            Ok(t) => t,
            Err(e) => {
                last_err = EmbedCallError {
                    message: format!(
                        "{label}: interrupted while reading response body: {}",
                        transport_failure(e)
                    ),
                    split_hint: true,
                };
                if attempt + 1 < MAX_ATTEMPTS {
                    tokio::time::sleep(retry_backoff(attempt, retry_after)).await;
                    continue;
                }
                return Err(last_err);
            }
        };

        if text.trim().is_empty() {
            last_err = EmbedCallError {
                message: format!("{label}: empty HTTP {} response body", status.as_u16()),
                split_hint: true,
            };
            if attempt + 1 < MAX_ATTEMPTS {
                tokio::time::sleep(retry_backoff(attempt, retry_after)).await;
                continue;
            }
            return Err(last_err);
        }

        match serde_json::from_str::<Value>(&text) {
            Ok(v) => return Ok(v),
            Err(e) => {
                let truncated = e.is_eof();
                last_err = EmbedCallError {
                    message: format!("unreadable {label}: {e}"),
                    split_hint: truncated,
                };
                if truncated && attempt + 1 < MAX_ATTEMPTS {
                    tokio::time::sleep(retry_backoff(attempt, retry_after)).await;
                    continue;
                }
                return Err(last_err);
            }
        }
    }

    Err(last_err)
}

async fn get_json(
    http: &reqwest::Client,
    url: &str,
    key: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let response = http
        .get(url)
        .timeout(timeout)
        .header("Authorization", format!("Bearer {key}"))
        .send()
        .await
        .map_err(|e| transport_failure(e).to_string())?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(ProviderFailure::from_http(status.as_u16(), &text).to_string());
    }
    let text = response
        .text()
        .await
        .map_err(|e| format!("reading model list failed: {}", transport_failure(e)))?;
    serde_json::from_str(&text).map_err(|e| format!("unreadable model list: {e}"))
}

// ---------------------------------------------------------------------------
// Strict embedding-model classification
// ---------------------------------------------------------------------------

fn string_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .collect()
        })
        .unwrap_or_default()
}

fn has_token_prefix(haystack: &str, prefix: &str) -> bool {
    if haystack.starts_with(prefix) {
        return true;
    }
    for sep in ['/', ':', '-', '_', ' ', '.'] {
        let needle = format!("{sep}{prefix}");
        if haystack.contains(&needle) {
            return true;
        }
    }
    false
}

/// Heuristic classifier over model ID / label for OpenAI-compatible gateways
/// that omit explicit modality metadata in `GET /models` (OpenAI, Ollama,
/// vLLM, LiteLLM, Azure, Mistral, Gemini OpenAI-compat, Voyage, Together…).
pub fn is_embedding_model_id(id: &str, label: Option<&str>) -> bool {
    let lower_id = id.trim().to_ascii_lowercase();
    if lower_id.is_empty() {
        return false;
    }
    let lower_label = label.unwrap_or("").trim().to_ascii_lowercase();
    let combined = if lower_label.is_empty() {
        lower_id.clone()
    } else {
        format!("{lower_id} {lower_label}")
    };

    // Never include rerankers, moderation, audio/speech/image generation, or
    // realtime/transcription models even if they mention "embed" in prose.
    for excluded in [
        "rerank",
        "moderation",
        "whisper",
        "tts-",
        "dall-e",
        "sora",
        "realtime",
        "transcribe",
        "audio-preview",
        "speech",
    ] {
        if lower_id.contains(excluded) {
            return false;
        }
    }

    // Explicit "embed" / "embedding" anywhere in the id or display name.
    if combined.contains("embed") {
        return true;
    }

    // Well-known dedicated embedding model families whose IDs omit "embed".
    const FAMILIES: &[&str] = &[
        "bge-",
        "gte-",
        "e5-",
        "multilingual-e5",
        "voyage-",
        "all-minilm",
        "all-mpnet",
        "paraphrase-multilingual",
        "sentence-transformers/",
        "jina-v",
        "stella_",
        "stella-",
        "uae-large",
        "instructor-",
        "snowflake-arctic-embed",
    ];
    FAMILIES.iter().any(|fam| has_token_prefix(&lower_id, fam))
}

/// Strict embedding-model predicate combining structured metadata from
/// OpenAI-compatible `/models` payloads with [`is_embedding_model_id`].
pub fn is_openai_embedding_entry(m: &Value, id: &str, label: Option<&str>) -> bool {
    // 1. Explicit output_modalities metadata (OpenRouter, Bedrock-style, LiteLLM).
    let out_mod = {
        let arch = string_list(m.pointer("/architecture/output_modalities"));
        if !arch.is_empty() {
            arch
        } else {
            string_list(m.get("output_modalities"))
        }
    };
    if !out_mod.is_empty() {
        return out_mod
            .iter()
            .any(|x| x == "embedding" || x == "embeddings");
    }

    // 2. Explicit architecture.modality string (e.g. "text->embedding", "text+image->embedding").
    if let Some(mod_str) = m
        .pointer("/architecture/modality")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
    {
        if mod_str.contains("->") {
            let rhs = mod_str.split("->").nth(1).unwrap_or("");
            return rhs.contains("embed");
        }
        if mod_str.contains("embed") {
            return true;
        }
    }

    // 3. Explicit type / model_type / mode / task fields (LiteLLM, Together, Fireworks, HF).
    for field in ["type", "model_type", "mode", "task", "pipeline_tag"] {
        if let Some(v) = m.get(field).and_then(Value::as_str) {
            let v = v.trim().to_ascii_lowercase();
            if matches!(
                v.as_str(),
                "embedding" | "embeddings" | "feature-extraction"
            ) {
                return true;
            }
            if matches!(
                v.as_str(),
                "chat"
                    | "completion"
                    | "completions"
                    | "image"
                    | "image_generation"
                    | "audio"
                    | "audio_speech"
                    | "audio_transcription"
                    | "rerank"
                    | "moderation"
                    | "video"
            ) {
                return false;
            }
        }
    }

    // 4. Explicit capabilities flags.
    if let Some(cap) = m.get("capabilities").and_then(Value::as_object) {
        if let Some(b) = cap
            .get("embedding")
            .or_else(|| cap.get("embeddings"))
            .and_then(Value::as_bool)
        {
            return b;
        }
    }

    // 5. Fallback to ID / display-name heuristic.
    is_embedding_model_id(id, label)
}

fn parse_openai_model_item(m: &Value) -> Option<(EmbeddingModelInfo, bool)> {
    let id = m.get("id")?.as_str()?.trim().to_string();
    if id.is_empty() {
        return None;
    }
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
        "max_input_tokens",
    ]
    .iter()
    .find_map(|k| number(m.get(*k)))
    .or_else(|| number(top.and_then(|t| t.get("context_length"))));
    let dimensions = [
        "dimensions",
        "embedding_dimensions",
        "output_vector_size",
        "vector_size",
    ]
    .iter()
    .find_map(|k| number(m.get(*k)))
    .filter(|n| *n > 0);
    let is_embed = is_openai_embedding_entry(m, &id, label.as_deref());
    Some((
        EmbeddingModelInfo {
            id,
            label,
            context_tokens,
            prices: crate::ModelPrices::from_openai_pricing(m.get("pricing")),
            dimensions,
        },
        is_embed,
    ))
}

/// List ONLY embedding models from an OpenAI-compatible endpoint.
///
/// Queries `GET {base_url}/models` and filters strictly to embedding models.
/// Also checks `GET {base_url}/embeddings/models` (used by gateways such as
/// OpenRouter that expose embedding models on a separate catalog route) and
/// merges any additional embedding models returned there.
pub async fn list_openai_embeddings(
    base_url: &str,
    api_key: &str,
    timeout: Duration,
) -> Result<Vec<EmbeddingModelInfo>, String> {
    let http = shared_http_client()?;
    let base = base_url.trim_end_matches('/');
    let mut by_id: BTreeMap<String, EmbeddingModelInfo> = BTreeMap::new();

    // Primary: GET {base}/models
    let primary_res = get_json(http, &format!("{base}/models"), api_key, timeout).await;
    // Secondary (optional, e.g. OpenRouter): GET {base}/embeddings/models
    let dedicated_res =
        get_json(http, &format!("{base}/embeddings/models"), api_key, timeout).await;

    let mut any_ok = false;
    if let Ok(body) = primary_res {
        any_ok = true;
        if let Some(items) = body
            .get("data")
            .and_then(|d| d.as_array())
            .or_else(|| body.as_array())
        {
            for m in items {
                if let Some((info, true)) = parse_openai_model_item(m) {
                    by_id.insert(info.id.clone(), info);
                }
            }
        }
    } else if let Err(e) = &primary_res {
        if dedicated_res.is_err() {
            return Err(e.clone());
        }
    }

    if let Ok(body) = dedicated_res {
        any_ok = true;
        if let Some(items) = body
            .get("data")
            .and_then(|d| d.as_array())
            .or_else(|| body.as_array())
        {
            for m in items {
                if let Some((info, _)) = parse_openai_model_item(m) {
                    // Entries from `/embeddings/models` are embedding models by
                    // definition, unless explicitly marked as non-embedding.
                    let explicitly_non_embed = {
                        let out_mod = string_list(m.pointer("/architecture/output_modalities"));
                        !out_mod.is_empty()
                            && !out_mod
                                .iter()
                                .any(|x| x == "embedding" || x == "embeddings")
                    };
                    if !explicitly_non_embed {
                        by_id.entry(info.id.clone()).or_insert(info);
                    }
                }
            }
        }
    }

    if !any_ok {
        return Err("the endpoint did not return a readable model list".into());
    }

    let mut out: Vec<EmbeddingModelInfo> = by_id.into_values().collect();
    out.sort_by(|a, b| {
        let la = a.label.as_deref().unwrap_or(&a.id).to_ascii_lowercase();
        let lb = b.label.as_deref().unwrap_or(&b.id).to_ascii_lowercase();
        la.cmp(&lb)
    });
    Ok(out)
}

/// List ONLY embedding models from Amazon Bedrock using the Bedrock API key
/// (`GET {control_base}/foundation-models?byOutputModality=EMBEDDING`).
pub async fn list_bedrock_embeddings(
    config: &BedrockConfig,
) -> Result<Vec<EmbeddingModelInfo>, String> {
    let http = shared_http_client()?;
    let base = config.control_base();
    let models = get_json(
        http,
        &format!("{base}/foundation-models?byOutputModality=EMBEDDING"),
        &config.api_key,
        config.timeout,
    )
    .await?;
    let summaries = models
        .get("modelSummaries")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::new();
    for m in &summaries {
        let Some(id) = m.get("modelId").and_then(|v| v.as_str()) else {
            continue;
        };
        // Strictly require EMBEDDING output modality.
        let out_mods = string_list(m.get("outputModalities"));
        if !out_mods.is_empty() && !out_mods.iter().any(|x| x == "embedding") {
            continue;
        }
        // Require TEXT input modality so text search embeddings work.
        let in_mods = string_list(m.get("inputModalities"));
        if !in_mods.is_empty() && !in_mods.iter().any(|x| x == "text") {
            continue;
        }
        // Only active models.
        let active = m
            .pointer("/modelLifecycle/status")
            .and_then(|s| s.as_str())
            .is_none_or(|s| s.eq_ignore_ascii_case("ACTIVE"));
        if !active {
            continue;
        }
        // Only on-demand invocable models (if the field is present).
        let on_demand = m
            .get("inferenceTypesSupported")
            .and_then(|t| t.as_array())
            .is_none_or(|t| t.is_empty() || t.iter().any(|x| x == "ON_DEMAND"));
        if !on_demand {
            continue;
        }
        let name = m.get("modelName").and_then(|v| v.as_str()).unwrap_or("");
        let provider = m.get("providerName").and_then(|v| v.as_str()).unwrap_or("");
        let label = match (provider.is_empty(), name.is_empty()) {
            (_, true) => None,
            (true, false) => Some(name.to_string()),
            (false, false) => Some(format!("{name} ({provider})")),
        };
        out.push(EmbeddingModelInfo {
            id: id.to_string(),
            label,
            context_tokens: bedrock_embedding_context(id),
            prices: Default::default(),
            dimensions: bedrock_embedding_default_dim(id),
        });
    }
    out.sort_by(|a, b| {
        let la = a.label.as_deref().unwrap_or(&a.id).to_ascii_lowercase();
        let lb = b.label.as_deref().unwrap_or(&b.id).to_ascii_lowercase();
        la.cmp(&lb)
    });
    Ok(out)
}

/// Known context limits (tokens) for common Amazon Bedrock embedding models.
fn bedrock_embedding_context(model_id: &str) -> Option<u32> {
    let base = base_model_id(model_id);
    if base.starts_with("amazon.titan-embed-text-v2") || base.starts_with("amazon.titan-embed-text")
    {
        Some(8_192)
    } else if base.starts_with("cohere.embed-v4") {
        Some(128_000)
    } else if base.starts_with("cohere.embed-") {
        Some(512)
    } else if base.starts_with("amazon.nova-") {
        Some(8_192)
    } else {
        None
    }
}

/// Default output dimension for well-known Bedrock embedding models.
fn bedrock_embedding_default_dim(model_id: &str) -> Option<u32> {
    let base = base_model_id(model_id);
    if base.starts_with("amazon.titan-embed-text-v2")
        || base.starts_with("amazon.titan-embed-image")
        || (base.starts_with("cohere.embed-") && !base.starts_with("cohere.embed-v4"))
        || base.starts_with("amazon.nova-")
    {
        Some(1024)
    } else if base.starts_with("amazon.titan-embed-text-v1") || base.starts_with("cohere.embed-v4")
    {
        Some(1536)
    } else {
        None
    }
}

/// List ONLY embedding models for an [`EmbeddingEndpoint`].
pub async fn list_embedding_models(
    endpoint: &EmbeddingEndpoint,
    timeout: Duration,
) -> Result<Vec<EmbeddingModelInfo>, String> {
    match endpoint {
        EmbeddingEndpoint::OpenAi { base_url, api_key } => {
            list_openai_embeddings(base_url, api_key, timeout).await
        }
        EmbeddingEndpoint::Bedrock { .. } => {
            let cfg = endpoint
                .bedrock_config("", timeout)
                .ok_or_else(|| "missing Bedrock configuration".to_string())?;
            list_bedrock_embeddings(&cfg).await
        }
    }
}

// ---------------------------------------------------------------------------
// Embedding execution
// ---------------------------------------------------------------------------

/// L2-normalize a vector in-place so cosine similarity reduces to dot product.
pub fn l2_normalize(v: &mut [f32]) {
    let norm = v
        .iter()
        .map(|x| (*x as f64) * (*x as f64))
        .sum::<f64>()
        .sqrt();
    if norm > 0.0 && norm.is_finite() {
        let inv = (1.0 / norm) as f32;
        for x in v.iter_mut() {
            *x *= inv;
        }
    }
}

/// Truncate text safely on UTF-8 char boundaries for models with tighter
/// input limits (e.g. Cohere v3 ~2048 chars, Titan/OpenAI ~24k chars).
fn safe_truncate(text: &str, max_chars: usize) -> &str {
    if text.chars().count() <= max_chars {
        return text;
    }
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

/// Safe non-empty text for providers (such as Cohere) that reject empty inputs.
fn non_empty_truncated(text: &str, max_chars: usize) -> &str {
    let s = safe_truncate(text, max_chars);
    if s.trim().is_empty() {
        " "
    } else {
        s
    }
}

/// Chunk a slice of texts by both item count and total character budget so
/// large batches of long documents stay well inside provider payload limits.
fn chunk_by_count_and_chars(
    texts: &[String],
    max_items: usize,
    max_chars_per_item: usize,
    max_total_chars: usize,
) -> Vec<&[String]> {
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < texts.len() {
        let mut end = start;
        let mut total_chars = 0usize;
        while end < texts.len() && (end - start) < max_items {
            let item_chars = texts[end].chars().count().min(max_chars_per_item).max(1);
            if end > start && total_chars + item_chars > max_total_chars {
                break;
            }
            total_chars += item_chars;
            end += 1;
        }
        chunks.push(&texts[start..end]);
        start = end;
    }
    chunks
}

/// Embed a slice of texts via OpenAI-compatible or Amazon Bedrock endpoint.
/// Automatically retries transient errors / truncated responses and adaptively
/// splits large batches in half if a batch hits a payload or stream limit.
/// All returned vectors are L2-normalized and verified to share one positive
/// dimension.
pub async fn embed_texts(
    endpoint: &EmbeddingEndpoint,
    model: &str,
    texts: &[String],
    purpose: EmbedPurpose,
    dimensions: Option<u32>,
    timeout: Duration,
) -> Result<EmbedBatchResult, String> {
    if texts.is_empty() {
        return Ok(EmbedBatchResult {
            vectors: Vec::new(),
            dimension: 0,
            input_tokens: 0,
        });
    }
    let http = shared_http_client()?;

    // Iterative work queue for adaptive batch halving when a large batch fails
    // due to payload size, timeout, or truncated/empty provider response.
    let mut queue: Vec<&[String]> = vec![texts];
    let mut all_vectors: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
    let mut total_tokens: u64 = 0;
    let mut expected_dim: Option<usize> = None;

    while let Some(slice) = queue.pop() {
        let attempt = match endpoint {
            EmbeddingEndpoint::OpenAi { base_url, api_key } => {
                embed_openai(http, base_url, api_key, model, slice, dimensions, timeout).await
            }
            EmbeddingEndpoint::Bedrock { .. } => {
                let cfg = endpoint
                    .bedrock_config(model, timeout)
                    .ok_or_else(|| "missing Bedrock configuration".to_string())?;
                embed_bedrock(http, &cfg, slice, purpose, dimensions).await
            }
        };

        let mut res = match attempt {
            Ok(r) => r,
            Err(err) if err.split_hint && slice.len() > 1 => {
                let mid = slice.len() / 2;
                queue.push(&slice[mid..]);
                queue.push(&slice[..mid]);
                continue;
            }
            Err(err) => return Err(err.message),
        };

        if res.vectors.len() != slice.len() {
            if slice.len() > 1 {
                let mid = slice.len() / 2;
                queue.push(&slice[mid..]);
                queue.push(&slice[..mid]);
                continue;
            }
            return Err(format!(
                "embedding provider returned {} vectors for {} inputs",
                res.vectors.len(),
                slice.len()
            ));
        }

        let dim = res.vectors.first().map(|v| v.len()).unwrap_or(0);
        if dim == 0 {
            return Err("embedding provider returned empty vectors".into());
        }
        let target_dim = *expected_dim.get_or_insert(dim);
        for v in &mut res.vectors {
            if v.len() != target_dim {
                return Err(format!(
                    "inconsistent embedding dimensions in batch: expected {target_dim}, got {}",
                    v.len()
                ));
            }
            l2_normalize(v);
        }

        if res.input_tokens == 0 {
            // Providers such as Bedrock Cohere Embed v3 omit token counts in the
            // JSON body: fall back to a deterministic token estimate so usage &
            // cost tracking remain accurate.
            total_tokens += slice
                .iter()
                .map(|t| crate::estimate_tokens(t).max(1) as u64)
                .sum::<u64>();
        } else {
            total_tokens += res.input_tokens;
        }
        all_vectors.extend(res.vectors);
    }

    let dimension = expected_dim.unwrap_or(0);
    Ok(EmbedBatchResult {
        vectors: all_vectors,
        dimension,
        input_tokens: total_tokens,
    })
}

async fn embed_openai(
    http: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    texts: &[String],
    dimensions: Option<u32>,
    timeout: Duration,
) -> Result<EmbedBatchResult, EmbedCallError> {
    let url = format!("{}/embeddings", base_url.trim_end_matches('/'));
    let inputs: Vec<&str> = texts
        .iter()
        .map(|t| non_empty_truncated(t, 24_000))
        .collect();
    let mut payload = json!({
        "model": model,
        "input": inputs,
    });
    if let Some(d) = dimensions {
        payload["dimensions"] = json!(d);
    }
    let body =
        post_json_with_retry(http, &url, api_key, &payload, timeout, "embedding response").await?;
    let data = body.get("data").and_then(Value::as_array).ok_or_else(|| {
        EmbedCallError::permanent("embedding response missing `data` array".to_string())
    })?;
    let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());
    for (fallback_idx, item) in data.iter().enumerate() {
        let idx = item
            .get("index")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(fallback_idx);
        let vec = parse_f32_array(item.get("embedding")).ok_or_else(|| {
            EmbedCallError::permanent("embedding entry missing numeric `embedding` array".into())
        })?;
        indexed.push((idx, vec));
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let vectors: Vec<Vec<f32>> = indexed.into_iter().map(|(_, v)| v).collect();
    let input_tokens = body
        .pointer("/usage/prompt_tokens")
        .or_else(|| body.pointer("/usage/total_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let dimension = vectors.first().map(|v| v.len()).unwrap_or(0);
    Ok(EmbedBatchResult {
        vectors,
        dimension,
        input_tokens,
    })
}

async fn invoke_bedrock_json(
    http: &reqwest::Client,
    config: &BedrockConfig,
    payload: &Value,
) -> Result<Value, EmbedCallError> {
    let url = format!(
        "{}/model/{}/invoke",
        config.runtime_base(),
        encode_segment(&config.model)
    );
    post_json_with_retry(
        http,
        &url,
        &config.api_key,
        payload,
        config.timeout,
        "Bedrock embedding response",
    )
    .await
}

async fn embed_bedrock(
    http: &reqwest::Client,
    config: &BedrockConfig,
    texts: &[String],
    purpose: EmbedPurpose,
    dimensions: Option<u32>,
) -> Result<EmbedBatchResult, EmbedCallError> {
    let base = base_model_id(&config.model);

    // Cohere Embed v3 / v4 supports native batching (up to 96 texts).
    // Also enforce a total-character budget per invoke call so a large batch
    // of long references stays fast and well inside Bedrock's response & payload
    // limits (96 x 1024 floats is ~1.2 MB of JSON text).
    if base.starts_with("cohere.embed-") {
        let is_v4 = base.starts_with("cohere.embed-v4");
        let max_chars = if is_v4 { 24_000 } else { 2_000 };
        let max_total_chars = if is_v4 { 96_000 } else { 48_000 };
        let input_type = match purpose {
            EmbedPurpose::Document => "search_document",
            EmbedPurpose::Query => "search_query",
        };
        let sub_chunks = chunk_by_count_and_chars(texts, 96, max_chars, max_total_chars);
        let mut all_vectors = Vec::with_capacity(texts.len());
        for chunk in sub_chunks {
            let batch_texts: Vec<&str> = chunk
                .iter()
                .map(|t| non_empty_truncated(t, max_chars))
                .collect();
            let mut payload = json!({
                "texts": batch_texts,
                "input_type": input_type,
                "truncate": "END",
            });
            if is_v4 {
                payload["embedding_types"] = json!(["float"]);
                if let Some(d) = dimensions {
                    payload["output_dimension"] = json!(d);
                }
            }
            let body = invoke_bedrock_json(http, config, &payload).await?;
            let vectors = extract_cohere_embeddings(&body).map_err(EmbedCallError::permanent)?;
            all_vectors.extend(vectors);
        }
        let dimension = all_vectors.first().map(|v| v.len()).unwrap_or(0);
        return Ok(EmbedBatchResult {
            vectors: all_vectors,
            dimension,
            input_tokens: 0,
        });
    }

    // Amazon Nova Multimodal Embeddings (single text per invoke).
    if base.starts_with("amazon.nova-") {
        let purpose_str = match purpose {
            EmbedPurpose::Document => "GENERIC_INDEX",
            EmbedPurpose::Query => "GENERIC_RETRIEVAL",
        };
        let mut vectors = Vec::with_capacity(texts.len());
        let mut total_tokens = 0u64;
        for t in texts {
            let mut single = json!({
                "embeddingPurpose": purpose_str,
                "text": {
                    "truncationMode": "END",
                    "value": non_empty_truncated(t, 24_000),
                },
            });
            if let Some(d) = dimensions {
                single["embeddingDimension"] = json!(d);
            }
            let payload = json!({
                "taskType": "SINGLE_EMBEDDING",
                "singleEmbeddingParams": single,
            });
            let body = invoke_bedrock_json(http, config, &payload).await?;
            let vec = extract_single_bedrock_embedding(&body).map_err(EmbedCallError::permanent)?;
            total_tokens += body
                .get("inputTextTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            vectors.push(vec);
        }
        let dimension = vectors.first().map(|v| v.len()).unwrap_or(0);
        return Ok(EmbedBatchResult {
            vectors,
            dimension,
            input_tokens: total_tokens,
        });
    }

    // Amazon Titan Embed Text v2, v1, Multimodal, and generic Bedrock models.
    let is_titan_v2 = base.starts_with("amazon.titan-embed-text-v2");
    let mut vectors = Vec::with_capacity(texts.len());
    let mut total_tokens = 0u64;
    for t in texts {
        let mut payload = json!({
            "inputText": non_empty_truncated(t, 24_000),
        });
        if is_titan_v2 {
            payload["normalize"] = json!(true);
            if let Some(d) = dimensions {
                payload["dimensions"] = json!(d);
            }
        }
        let body = invoke_bedrock_json(http, config, &payload).await?;
        let vec = extract_single_bedrock_embedding(&body).map_err(EmbedCallError::permanent)?;
        total_tokens += body
            .get("inputTextTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        vectors.push(vec);
    }
    let dimension = vectors.first().map(|v| v.len()).unwrap_or(0);
    Ok(EmbedBatchResult {
        vectors,
        dimension,
        input_tokens: total_tokens,
    })
}

fn parse_f32_array(v: Option<&Value>) -> Option<Vec<f32>> {
    let arr = v?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let f = item.as_f64()?;
        if !f.is_finite() {
            return None;
        }
        out.push(f as f32);
    }
    (!out.is_empty()).then_some(out)
}

fn extract_cohere_embeddings(body: &Value) -> Result<Vec<Vec<f32>>, String> {
    // Cohere v4: {"embeddings": {"float": [[...], ...]}}
    if let Some(arr) = body.pointer("/embeddings/float").and_then(Value::as_array) {
        let vecs: Option<Vec<Vec<f32>>> = arr.iter().map(|v| parse_f32_array(Some(v))).collect();
        if let Some(vecs) = vecs {
            return Ok(vecs);
        }
    }
    // Cohere v3: {"embeddings": [[...], ...]}
    if let Some(arr) = body.get("embeddings").and_then(Value::as_array) {
        let vecs: Option<Vec<Vec<f32>>> = arr.iter().map(|v| parse_f32_array(Some(v))).collect();
        if let Some(vecs) = vecs {
            return Ok(vecs);
        }
    }
    Err("Bedrock Cohere response missing `embeddings` vectors".into())
}

fn extract_single_bedrock_embedding(body: &Value) -> Result<Vec<f32>, String> {
    if let Some(v) = parse_f32_array(body.get("embedding")) {
        return Ok(v);
    }
    if let Some(v) = parse_f32_array(body.pointer("/embeddings/0/embedding")) {
        return Ok(v);
    }
    if let Some(v) = parse_f32_array(body.pointer("/embeddings/float/0")) {
        return Ok(v);
    }
    if let Some(v) = parse_f32_array(body.pointer("/embeddings/0")) {
        return Ok(v);
    }
    if let Some(v) = parse_f32_array(body.pointer("/data/0/embedding")) {
        return Ok(v);
    }
    Err("Bedrock response missing numeric embedding vector".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn mock_http_server(
        responses: Vec<(&'static str, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<(String, String)>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..responses.len() {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65_536];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("").to_string();
                let path = first_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                let body_part = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                seen.push((path.clone(), body_part));
                let resp_body = responses
                    .iter()
                    .find(|(p, _)| path == *p)
                    .map(|(_, b)| b.clone());
                let raw = match resp_body {
                    Some(b) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        b.len(),
                        b
                    ),
                    None => {
                        let nf = r#"{"error":"not_found"}"#;
                        format!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            nf.len(),
                            nf
                        )
                    }
                };
                stream.write_all(raw.as_bytes()).await.unwrap();
            }
            seen
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn openai_embedding_filter_keeps_only_embedding_models() {
        let should_keep = [
            json!({"id": "text-embedding-3-small"}),
            json!({"id": "text-embedding-3-large"}),
            json!({"id": "text-embedding-ada-002"}),
            json!({"id": "nomic-embed-text:latest"}),
            json!({"id": "baai/bge-m3"}),
            json!({"id": "intfloat/multilingual-e5-large"}),
            json!({"id": "voyage-3-large"}),
            json!({"id": "mistral-embed"}),
            json!({"id": "custom/vector-v1", "architecture": {"output_modalities": ["embedding"]}}),
            json!({"id": "custom/feat", "type": "embedding"}),
            json!({"id": "custom/cap", "capabilities": {"embedding": true}}),
        ];
        for m in &should_keep {
            let id = m["id"].as_str().unwrap();
            assert!(
                is_openai_embedding_entry(m, id, None),
                "expected embedding model to be kept: {m}"
            );
        }

        let should_drop = [
            json!({"id": "gpt-4o"}),
            json!({"id": "gpt-5.4-mini"}),
            json!({"id": "anthropic/claude-sonnet-4.5"}),
            json!({"id": "deepseek/deepseek-v4.1-flash"}),
            json!({"id": "whisper-1"}),
            json!({"id": "tts-1-hd"}),
            json!({"id": "dall-e-3"}),
            json!({"id": "omni-moderation-latest"}),
            json!({"id": "cohere/rerank-v3.5"}),
            json!({"id": "bge-reranker-v2-m3"}),
            json!({"id": "text-embedding-fake", "architecture": {"output_modalities": ["text"]}}),
            json!({"id": "embed-chat", "type": "chat"}),
        ];
        for m in &should_drop {
            let id = m["id"].as_str().unwrap();
            assert!(
                !is_openai_embedding_entry(m, id, None),
                "expected non-embedding model to be filtered out: {m}"
            );
        }
    }

    #[tokio::test]
    async fn openai_list_and_embed_filters_models_and_normalizes_vectors() {
        let (base, handle) = mock_http_server(vec![
            (
                "/v1/models",
                json!({
                    "data": [
                        {"id": "gpt-5"},
                        {"id": "text-embedding-3-small", "context_length": 8192},
                        {"id": "bge-reranker-large"},
                        {"id": "baai/bge-m3"}
                    ]
                })
                .to_string(),
            ),
            ("/v1/embeddings/models", json!({"data": []}).to_string()),
            (
                "/v1/embeddings",
                json!({
                    "data": [
                        {"index": 1, "embedding": [0.0, 4.0, 3.0]},
                        {"index": 0, "embedding": [3.0, 4.0, 0.0]}
                    ],
                    "usage": {"prompt_tokens": 12}
                })
                .to_string(),
            ),
        ])
        .await;

        let endpoint = EmbeddingEndpoint::OpenAi {
            base_url: format!("{base}/v1"),
            api_key: "sk-test".into(),
        };
        let listed = list_embedding_models(&endpoint, Duration::from_secs(5))
            .await
            .unwrap();
        let ids: Vec<&str> = listed.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["baai/bge-m3", "text-embedding-3-small"]);

        let res = embed_texts(
            &endpoint,
            "text-embedding-3-small",
            &["first".into(), "second".into()],
            EmbedPurpose::Document,
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(res.dimension, 3);
        assert_eq!(res.input_tokens, 12);
        // Sorted by index and L2-normalized: (3,4,0)/5 = (0.6, 0.8, 0.0)
        assert!((res.vectors[0][0] - 0.6).abs() < 1e-5);
        assert!((res.vectors[0][1] - 0.8).abs() < 1e-5);
        assert!((res.vectors[1][1] - 0.8).abs() < 1e-5);
        assert!((res.vectors[1][2] - 0.6).abs() < 1e-5);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn bedrock_list_and_embed_filters_to_embedding_models_only() {
        let (base, handle) = mock_http_server(vec![
            (
                "/foundation-models?byOutputModality=EMBEDDING",
                json!({
                    "modelSummaries": [
                        {
                            "modelId": "amazon.titan-embed-text-v2:0",
                            "modelName": "Titan Text Embeddings V2",
                            "providerName": "Amazon",
                            "inputModalities": ["TEXT"],
                            "outputModalities": ["EMBEDDING"],
                            "inferenceTypesSupported": ["ON_DEMAND"],
                            "modelLifecycle": {"status": "ACTIVE"}
                        },
                        {
                            "modelId": "anthropic.claude-sonnet-4-5",
                            "modelName": "Claude Sonnet",
                            "providerName": "Anthropic",
                            "inputModalities": ["TEXT"],
                            "outputModalities": ["TEXT"],
                            "inferenceTypesSupported": ["ON_DEMAND"],
                            "modelLifecycle": {"status": "ACTIVE"}
                        },
                        {
                            "modelId": "cohere.embed-english-v3",
                            "modelName": "Embed English",
                            "providerName": "Cohere",
                            "inputModalities": ["TEXT"],
                            "outputModalities": ["EMBEDDING"],
                            "inferenceTypesSupported": ["ON_DEMAND"],
                            "modelLifecycle": {"status": "ACTIVE"}
                        },
                        {
                            "modelId": "legacy.embed-old",
                            "modelName": "Legacy Embed",
                            "providerName": "Old",
                            "inputModalities": ["TEXT"],
                            "outputModalities": ["EMBEDDING"],
                            "inferenceTypesSupported": ["ON_DEMAND"],
                            "modelLifecycle": {"status": "LEGACY"}
                        }
                    ]
                })
                .to_string(),
            ),
            (
                "/model/amazon.titan-embed-text-v2%3A0/invoke",
                json!({
                    "embedding": [0.6, 0.8],
                    "inputTextTokenCount": 5
                })
                .to_string(),
            ),
            (
                "/model/cohere.embed-english-v3/invoke",
                json!({
                    "embeddings": [[1.0, 0.0], [0.0, 1.0]]
                })
                .to_string(),
            ),
        ])
        .await;

        let endpoint = EmbeddingEndpoint::Bedrock {
            region: "us-east-1".into(),
            api_key: "bedrock-key".into(),
            runtime_endpoint: Some(base.clone()),
            control_endpoint: Some(base),
        };
        let listed = list_embedding_models(&endpoint, Duration::from_secs(5))
            .await
            .unwrap();
        let ids: Vec<&str> = listed.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["cohere.embed-english-v3", "amazon.titan-embed-text-v2:0"]
        );

        let titan = embed_texts(
            &endpoint,
            "amazon.titan-embed-text-v2:0",
            &["hello".into()],
            EmbedPurpose::Query,
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(titan.dimension, 2);
        assert_eq!(titan.input_tokens, 5);

        let cohere = embed_texts(
            &endpoint,
            "cohere.embed-english-v3",
            &["doc 1".into(), "doc 2".into()],
            EmbedPurpose::Document,
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(cohere.vectors.len(), 2);
        assert_eq!(cohere.dimension, 2);
        let seen = handle.await.unwrap();
        assert!(seen[2].1.contains("\"input_type\":\"search_document\""));
    }

    #[tokio::test]
    async fn bedrock_cohere_retries_empty_body_and_splits_oversized_batches() {
        // Mock server:
        // - Returns empty HTTP 200 body whenever batch has > 2 texts (forcing
        //   retries + adaptive batch halving from 4 -> 2 + 2).
        // - Returns 429 once on the first 2-item sub-batch, then succeeds.
        // - Rejects any empty string "" inside `texts`.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut throttled_once = false;
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 65_536];
                let Ok(n) = stream.read(&mut buf).await else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let body_part = req.split("\r\n\r\n").nth(1).unwrap_or("");
                let parsed: Value = serde_json::from_str(body_part).unwrap_or(Value::Null);
                let texts = parsed
                    .get("texts")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();

                let raw = if texts.iter().any(|t| t.as_str().unwrap_or("").is_empty()) {
                    let b = r#"{"message":"empty text not allowed"}"#;
                    format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        b.len(),
                        b
                    )
                } else if texts.len() > 2 {
                    // Simulate Bedrock returning empty 200 body on oversized batch.
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else if !throttled_once {
                    throttled_once = true;
                    let b = r#"{"message":"Too many requests"}"#;
                    format!(
                        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        b.len(),
                        b
                    )
                } else {
                    let vecs: Vec<Vec<f32>> = texts
                        .iter()
                        .map(|t| {
                            let tag = t.as_str().unwrap_or("").len() as f32 + 1.0;
                            vec![tag, 1.0]
                        })
                        .collect();
                    let b = json!({ "embeddings": vecs }).to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        b.len(),
                        b
                    )
                };
                let _ = stream.write_all(raw.as_bytes()).await;
            }
        });

        let endpoint = EmbeddingEndpoint::Bedrock {
            region: "us-east-1".into(),
            api_key: "bedrock-key".into(),
            runtime_endpoint: Some(format!("http://{addr}")),
            control_endpoint: Some(format!("http://{addr}")),
        };
        let inputs = vec![
            "alpha".to_string(),
            "".to_string(), // empty text must be guarded to " "
            "gamma document".to_string(),
            "delta".to_string(),
        ];
        let res = embed_texts(
            &endpoint,
            "cohere.embed-multilingual-v3",
            &inputs,
            EmbedPurpose::Document,
            None,
            Duration::from_secs(5),
        )
        .await
        .expect("should recover via retry + adaptive split");
        assert_eq!(res.vectors.len(), 4);
        assert_eq!(res.dimension, 2);
        assert!(res.input_tokens > 0);
        server.abort();
    }
}
