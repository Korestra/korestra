// SPDX-License-Identifier: Apache-2.0
//! Model prices from LiteLLM's public price list.
//!
//! The list (`model_prices_and_context_window.json`) holds, per model, its
//! price per token for input, output, cache reads and cache writes, under
//! the key LiteLLM calls the model by. Korestra's model ids are what the
//! provider calls them — a Bedrock profile (`us.anthropic.claude-…-v1:0`), a
//! gateway's `vendor/model` — so a model is found by its exact key first, then
//! by its **name**: the same model under another prefix, never a model whose
//! name merely starts the same (`gpt-5` is not `gpt-5.4`).

use std::collections::HashMap;

use serde_json::Value;

use crate::usage::ModelPrices;

/// Where a model is served from, which decides whose price of it is used when
/// several sellers list it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceHint {
    /// Amazon Bedrock: Bedrock's own entries first.
    Bedrock,
    /// An OpenAI-compatible endpoint: the model's vendor's own entry first.
    OpenAiCompatible,
}

/// A model's prices and the list key they came from.
#[derive(Debug, Clone, PartialEq)]
pub struct PriceMatch {
    pub prices: ModelPrices,
    pub key: String,
    /// The kinds of files the list says the model takes.
    pub media: MediaSupport,
    /// The most the model writes in one reply (`max_output_tokens`), when
    /// the list says.
    pub max_output: Option<u32>,
}

/// Which kinds of files a model takes as input; `None` when nothing says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaSupport {
    pub image: Option<bool>,
    pub audio: Option<bool>,
    pub video: Option<bool>,
    pub pdf: Option<bool>,
}

#[derive(Debug, Clone)]
struct Entry {
    key: String,
    provider: String,
    prices: ModelPrices,
    media: MediaSupport,
    max_output: Option<u32>,
}

/// The parsed list: every text model that has an input and an output price,
/// plus a separate index of priced embedding models (`mode == "embedding"`).
#[derive(Debug, Clone, Default)]
pub struct PriceBook {
    entries: Vec<Entry>,
    by_key: HashMap<String, usize>,
    by_name: HashMap<String, Vec<usize>>,
    embedding_entries: Vec<Entry>,
    embedding_by_key: HashMap<String, usize>,
    embedding_by_name: HashMap<String, Vec<usize>>,
}

/// Bedrock inference-profile prefixes (`us.anthropic.…`).
const REGIONS: &[&str] = &[
    "us-gov", "global", "apac", "us", "eu", "jp", "au", "ca", "sa", "me", "af", "in",
];
/// Bedrock vendor prefixes (`anthropic.claude-…`).
const VENDORS: &[&str] = &[
    "anthropic",
    "amazon",
    "openai",
    "meta",
    "mistral",
    "cohere",
    "ai21",
    "deepseek",
    "qwen",
    "moonshotai",
    "moonshot",
    "google",
    "writer",
    "zai",
    "minimax",
    "nvidia",
    "xai",
    "twelvelabs",
    "stability",
];
/// Sellers that are the model's own maker, preferred over resellers.
const MAKERS: &[&str] = &[
    "openai",
    "anthropic",
    "deepseek",
    "gemini",
    "xai",
    "mistral",
    "moonshot",
    "zai",
    "minimax",
    "cohere",
];

/// A gateway's vendor spelling → the list's provider name.
fn vendor_provider(vendor: &str) -> &str {
    match vendor {
        "google" => "gemini",
        "x-ai" => "xai",
        "moonshotai" => "moonshot",
        "z-ai" => "zai",
        "mistralai" => "mistral",
        other => other,
    }
}

/// The part of a Bedrock id before its first dot, when it is a region.
fn region_of(id: &str) -> Option<&str> {
    let (first, rest) = id.split_once('.')?;
    (REGIONS.contains(&first) && !rest.is_empty()).then_some(first)
}

/// The id without a proxy's `bedrock/` prefix when it is Bedrock's: that
/// prefix, a Bedrock region (`us.anthropic.…`) or a Bedrock vendor
/// (`anthropic.claude-…`, `openai.gpt-…`) in front of it.
fn bedrock_style(id: &str) -> Option<&str> {
    let lower = id.to_lowercase();
    for prefix in ["bedrock_converse/", "bedrock_mantle/", "bedrock/"] {
        if lower.starts_with(prefix) {
            return Some(&id[prefix.len()..]);
        }
    }
    let first = lower.split_once('.').map(|(f, _)| f)?;
    (!lower.contains('/') && (REGIONS.contains(&first) || VENDORS.contains(&first))).then_some(id)
}

/// What a model is called without its seller: the last path segment, without
/// a Bedrock region or vendor prefix or `-v1:0` version, lower case, letters
/// and digits only — so `4.5` and `4-5` are the same name.
fn name_of(id: &str) -> String {
    let lower = id.to_lowercase();
    let mut name = lower.rsplit('/').next().unwrap_or(&lower);
    if let Some(region) = region_of(name) {
        name = &name[region.len() + 1..];
    }
    if let Some((vendor, rest)) = name.split_once('.') {
        if VENDORS.contains(&vendor) && !rest.is_empty() {
            name = rest;
        }
    }
    // Bedrock's version suffix: `-v1:0`, `-v2`.
    let trimmed = match name.rfind("-v") {
        Some(i)
            if name[i + 2..]
                .chars()
                .all(|c| c.is_ascii_digit() || c == ':')
                && name[i + 2..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit()) =>
        {
            &name[..i]
        }
        _ => name,
    };
    trimmed
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

fn per_token(entry: &Value, field: &str) -> Option<f64> {
    let n = entry.get(field)?.as_f64()?;
    (n.is_finite() && n >= 0.0).then_some(n * 1_000_000.0)
}

impl PriceBook {
    /// Read the list. Entries that are not text models with a price (the
    /// `sample_spec`, images, embeddings, an all-zero placeholder) are left
    /// out; a document with none is not a price list.
    pub fn parse(json: &str) -> Result<Self, String> {
        let root: Value = serde_json::from_str(json).map_err(|e| format!("not JSON: {e}"))?;
        let Value::Object(map) = root else {
            return Err("not a price list: expected a JSON object".into());
        };
        let mut book = PriceBook::default();
        for (key, entry) in &map {
            if key == "sample_spec" {
                continue;
            }
            let mode = entry.get("mode").and_then(Value::as_str).unwrap_or("");
            if mode == "embedding" {
                if let Some(input) = per_token(entry, "input_cost_per_token") {
                    if input > 0.0 {
                        let prices = ModelPrices {
                            input: Some(input),
                            output: Some(0.0),
                            cache_read: None,
                            cache_write: None,
                            cache_write_1h: None,
                        };
                        let at = book.embedding_entries.len();
                        book.embedding_by_key.insert(key.to_lowercase(), at);
                        book.embedding_by_name
                            .entry(name_of(key))
                            .or_default()
                            .push(at);
                        book.embedding_entries.push(Entry {
                            key: key.clone(),
                            provider: entry
                                .get("litellm_provider")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            prices,
                            media: MediaSupport::default(),
                            max_output: None,
                        });
                    }
                }
                continue;
            }
            if !matches!(mode, "chat" | "responses" | "completion") {
                continue;
            }
            let (Some(input), Some(output)) = (
                per_token(entry, "input_cost_per_token"),
                per_token(entry, "output_cost_per_token"),
            ) else {
                continue;
            };
            if input == 0.0 && output == 0.0 {
                continue;
            }
            let prices = ModelPrices {
                input: Some(input),
                output: Some(output),
                cache_read: per_token(entry, "cache_read_input_token_cost"),
                // The 5-minute cache write, and the dearer one-hour one.
                cache_write: per_token(entry, "cache_creation_input_token_cost"),
                cache_write_1h: per_token(entry, "cache_creation_input_token_cost_above_1hr"),
            };
            let at = book.entries.len();
            book.by_key.insert(key.to_lowercase(), at);
            book.by_name.entry(name_of(key)).or_default().push(at);
            let flag = |k: &str| entry.get(k).and_then(Value::as_bool);
            book.entries.push(Entry {
                key: key.clone(),
                provider: entry
                    .get("litellm_provider")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                prices,
                media: MediaSupport {
                    image: flag("supports_vision"),
                    audio: flag("supports_audio_input"),
                    video: flag("supports_video_input"),
                    pdf: flag("supports_pdf_input"),
                },
                // Only the explicit field: LiteLLM's legacy `max_tokens` is
                // sometimes the input window.
                max_output: entry
                    .get("max_output_tokens")
                    .and_then(Value::as_u64)
                    .filter(|n| *n >= 1_024)
                    .and_then(|n| u32::try_from(n).ok()),
            });
        }
        if book.entries.is_empty() {
            return Err("not a price list: no model with an input and an output price".into());
        }
        Ok(book)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The prices of `model` as the endpoint `hint` calls it: its exact key,
    /// else the same model under another prefix (the best seller for the
    /// endpoint). `None` when the list has no model of that name.
    pub fn lookup(&self, model: &str, hint: PriceHint) -> Option<PriceMatch> {
        Self::lookup_in(&self.entries, &self.by_key, &self.by_name, model, hint)
    }

    /// The prices of an embedding model (`mode == "embedding"` in LiteLLM's
    /// price list). Kept separate from text models so chat pricing never
    /// collides with embedding pricing.
    pub fn lookup_embedding(&self, model: &str, hint: PriceHint) -> Option<PriceMatch> {
        Self::lookup_in(
            &self.embedding_entries,
            &self.embedding_by_key,
            &self.embedding_by_name,
            model,
            hint,
        )
    }

    fn lookup_in(
        entries: &[Entry],
        by_key: &HashMap<String, usize>,
        by_name: &HashMap<String, Vec<usize>>,
        model: &str,
        hint: PriceHint,
    ) -> Option<PriceMatch> {
        // An id that is Bedrock's — its profile prefix, its vendor prefix, or a
        // proxy's `bedrock/` — is priced by Bedrock even behind an
        // OpenAI-compatible endpoint (a gateway in front of Bedrock keeps them).
        let (model, hint) = match bedrock_style(model.trim()) {
            Some(id) => (id, PriceHint::Bedrock),
            None => (model.trim(), hint),
        };
        let found = |e: &Entry| PriceMatch {
            prices: e.prices,
            key: e.key.clone(),
            media: e.media,
            max_output: e.max_output,
        };
        if let Some(&at) = by_key.get(&model.to_lowercase()) {
            return Some(found(&entries[at]));
        }
        let name = name_of(model);
        if name.is_empty() {
            return None;
        }
        let lower = model.to_lowercase();
        by_name
            .get(&name)?
            .iter()
            .map(|&at| &entries[at])
            .min_by(|a, b| {
                rank(a, &lower, hint)
                    .cmp(&rank(b, &lower, hint))
                    .then(a.key.len().cmp(&b.key.len()))
                    .then(a.key.cmp(&b.key))
            })
            .map(found)
    }
}

/// How well an entry's seller suits the endpoint: smaller is better.
fn rank(entry: &Entry, model: &str, hint: PriceHint) -> (u8, u8) {
    let provider = entry.provider.as_str();
    let key = entry.key.to_lowercase();
    let is_bedrock = provider.starts_with("bedrock");
    // `bedrock/us-east-1/…`, `bedrock_mantle/us-gov-west-1/…`: a region's or a
    // commitment's price, not the standard one.
    let path = key
        .strip_prefix("bedrock_mantle/")
        .or_else(|| key.strip_prefix("bedrock/"))
        .unwrap_or(&key);
    let regional_path = is_bedrock && path.contains('/');
    match hint {
        PriceHint::Bedrock => {
            // Within Bedrock's entries: the model's own region prefix, then no
            // prefix, then another region's.
            let wanted = region_of(model);
            let has = region_of(path);
            let prefix = match (wanted, has) {
                (Some(w), Some(h)) if w == h => 0,
                (_, None) => 1,
                _ => 2,
            };
            let tier = match (is_bedrock, regional_path) {
                (true, false) => 0,
                (true, true) => 1,
                (false, _) if MAKERS.contains(&provider) => 2,
                _ => 3,
            };
            (tier, prefix)
        }
        PriceHint::OpenAiCompatible => {
            let vendor = model.split_once('/').map(|(v, _)| vendor_provider(v));
            let tier = if vendor == Some(provider) || MAKERS.contains(&provider) {
                0
            } else if provider == "openrouter" {
                1
            } else if is_bedrock {
                if regional_path {
                    4
                } else {
                    3
                }
            } else {
                2
            };
            // The model's own vendor before other makers.
            (tier, u8::from(vendor != Some(provider)))
        }
    }
}
