// SPDX-License-Identifier: Apache-2.0
//! Tokens a model call used and what they cost.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Tokens used by one call or summed over many. `input` is the whole prompt;
/// `cache_read` and `cache_write` are parts of it. `output` includes any
/// reasoning, as providers bill it. `cache_write_1h` is the part of
/// `cache_write` written for an hour, priced higher.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub calls: u64,
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_1h: u64,
    pub output: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn count(v: &Value, pointers: &[&str]) -> Option<u64> {
    pointers
        .iter()
        .find_map(|p| v.pointer(p).and_then(Value::as_u64))
}

impl TokenUsage {
    pub fn add(&mut self, other: &TokenUsage) {
        self.calls += other.calls;
        self.input += other.input;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.cache_write_1h += other.cache_write_1h;
        self.output += other.output;
    }

    /// What was used after `earlier` was taken.
    pub fn since(&self, earlier: &TokenUsage) -> TokenUsage {
        TokenUsage {
            calls: self.calls.saturating_sub(earlier.calls),
            input: self.input.saturating_sub(earlier.input),
            cache_read: self.cache_read.saturating_sub(earlier.cache_read),
            cache_write: self.cache_write.saturating_sub(earlier.cache_write),
            cache_write_1h: self.cache_write_1h.saturating_sub(earlier.cache_write_1h),
            output: self.output.saturating_sub(earlier.output),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == TokenUsage::default()
    }

    /// An OpenAI-compatible `usage` object. `prompt_tokens` is the whole
    /// prompt, cache reads in `prompt_tokens_details.cached_tokens`, cache
    /// writes in `cache_creation_input_tokens` (some gateways),
    /// `prompt_tokens_details.cache_write_tokens` (OpenRouter) or
    /// `input_tokens_details.cache_write_tokens` (Responses). A proxy that
    /// counts the cached parts outside `prompt_tokens` (Anthropic's way) is
    /// recognised by the parts exceeding it, and they are added.
    pub fn from_openai(usage: &Value) -> TokenUsage {
        TokenUsage::from_openai_asked(usage, false)
    }

    /// `from_openai` for a call whose cache marks all asked for an hour
    /// (`long`): Anthropic's `cache_creation.ephemeral_1h_input_tokens` says
    /// how much was written for an hour; without that breakdown, all of it.
    pub fn from_openai_asked(usage: &Value, long: bool) -> TokenUsage {
        if !usage.is_object() {
            return TokenUsage::default();
        }
        let prompt = count(usage, &["/prompt_tokens", "/input_tokens"]).unwrap_or(0);
        let cache_read = count(
            usage,
            &[
                "/prompt_tokens_details/cached_tokens",
                "/input_tokens_details/cached_tokens",
                "/cache_read_input_tokens",
            ],
        )
        .unwrap_or(0);
        let cache_write = count(
            usage,
            &[
                "/prompt_tokens_details/cache_write_tokens",
                "/input_tokens_details/cache_write_tokens",
                "/cache_creation_input_tokens",
                "/prompt_tokens_details/cache_creation_tokens",
            ],
        )
        .unwrap_or(0);
        let input = if cache_read + cache_write > prompt {
            prompt + cache_read + cache_write
        } else {
            prompt
        };
        let breakdown = ["/cache_creation", "/prompt_tokens_details/cache_creation"]
            .iter()
            .find_map(|p| usage.pointer(p).filter(|v| v.is_object()));
        let cache_write_1h = match breakdown {
            Some(b) => b["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0),
            None if long => cache_write,
            None => 0,
        }
        .min(cache_write);
        TokenUsage {
            calls: 1,
            input,
            cache_read,
            cache_write,
            cache_write_1h,
            output: count(usage, &["/completion_tokens", "/output_tokens"]).unwrap_or(0),
        }
    }

    /// Bedrock Converse `usage`: `inputTokens` is the uncached part.
    pub fn from_bedrock(usage: &Value) -> TokenUsage {
        TokenUsage::from_bedrock_asked(usage, false)
    }

    /// `from_bedrock` for a call whose cache points all asked for an hour
    /// (`long`): `cacheDetails` says what was written for how long; without
    /// it, all of the writes were for an hour.
    pub fn from_bedrock_asked(usage: &Value, long: bool) -> TokenUsage {
        if !usage.is_object() {
            return TokenUsage::default();
        }
        let uncached = count(usage, &["/inputTokens"]).unwrap_or(0);
        let cache_read = count(usage, &["/cacheReadInputTokens"]).unwrap_or(0);
        let cache_write = count(usage, &["/cacheWriteInputTokens"]).unwrap_or(0);
        let cache_write_1h = match usage["cacheDetails"].as_array() {
            Some(details) => details
                .iter()
                .filter(|d| d["ttl"] == "1h")
                .filter_map(|d| d["inputTokens"].as_u64())
                .sum(),
            None if long => cache_write,
            None => 0,
        }
        .min(cache_write);
        TokenUsage {
            calls: 1,
            input: uncached + cache_read + cache_write,
            cache_read,
            cache_write,
            cache_write_1h,
            output: count(usage, &["/outputTokens"]).unwrap_or(0),
        }
    }
}

/// US dollars per million tokens; `None` is not known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPrices {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    /// The 5-minute (or only) cache write.
    pub cache_write: Option<f64>,
    /// The one-hour cache write (Claude).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h: Option<f64>,
}

/// A provider's per-token price as a per-million one. Negative ("varies"),
/// missing or unreadable is unknown.
fn per_million(v: Option<&Value>) -> Option<f64> {
    let per_token = match v? {
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        Value::Number(n) => n.as_f64()?,
        _ => return None,
    };
    (per_token.is_finite() && per_token >= 0.0).then_some(per_token * 1_000_000.0)
}

impl ModelPrices {
    /// Each price from `self`, else from `fallback`.
    pub fn or(self, fallback: ModelPrices) -> ModelPrices {
        ModelPrices {
            input: self.input.or(fallback.input),
            output: self.output.or(fallback.output),
            cache_read: self.cache_read.or(fallback.cache_read),
            cache_write: self.cache_write.or(fallback.cache_write),
            cache_write_1h: self.cache_write_1h.or(fallback.cache_write_1h),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == ModelPrices::default()
    }

    /// An OpenAI-compatible model list's `pricing` (US dollars per token).
    pub fn from_openai_pricing(pricing: Option<&Value>) -> ModelPrices {
        let Some(p) = pricing else {
            return ModelPrices::default();
        };
        ModelPrices {
            input: per_million(p.get("prompt")),
            output: per_million(p.get("completion")),
            cache_read: per_million(p.get("input_cache_read")),
            cache_write: per_million(p.get("input_cache_write")),
            cache_write_1h: None,
        }
    }

    /// What `usage` cost, in US dollars. A cache price known nowhere is the
    /// input price (what those tokens cost uncached) — except a one-hour
    /// write's, which is twice the input price, Anthropic's published rate
    /// (only Claude writes for an hour); without an input and an output price
    /// the cost is unknown.
    pub fn cost(&self, usage: &TokenUsage) -> Option<f64> {
        let input = self.input?;
        let output = self.output?;
        let cached = usage.cache_read + usage.cache_write;
        let uncached = usage.input.saturating_sub(cached);
        let long = usage.cache_write_1h.min(usage.cache_write);
        let short = usage.cache_write - long;
        let dollars = uncached as f64 * input
            + usage.cache_read as f64 * self.cache_read.unwrap_or(input)
            + short as f64 * self.cache_write.unwrap_or(input)
            + long as f64 * self.cache_write_1h.unwrap_or(2.0 * input)
            + usage.output as f64 * output;
        Some(dollars / 1_000_000.0)
    }
}
