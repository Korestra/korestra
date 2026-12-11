// SPDX-License-Identifier: Apache-2.0
//! Per-model request options and token estimation.

use serde::{Deserialize, Serialize};

/// How hard a reasoning model should think. What each value becomes on the
/// wire depends on the provider and the model family; a model without a
/// reasoning control gets nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 7] = [
        Effort::None,
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
        Effort::Max,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Effort::None => "none",
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

impl std::fmt::Display for Effort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Effort {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Ok(Effort::None),
            "minimal" => Ok(Effort::Minimal),
            "low" => Ok(Effort::Low),
            "medium" => Ok(Effort::Medium),
            "high" => Ok(Effort::High),
            "xhigh" | "x-high" => Ok(Effort::XHigh),
            "max" => Ok(Effort::Max),
            other => Err(format!(
                "unknown reasoning effort {other:?}: use none, minimal, low, medium, high, xhigh or max"
            )),
        }
    }
}

/// Options a provider applies to every request it sends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProviderOptions {
    /// `None`: send no reasoning setting at all (the model's default).
    pub effort: Option<Effort>,
    /// Upper bound on generated tokens, when the operator set one.
    pub max_output_tokens: Option<u32>,
    /// The most this model can write in one reply, when a model list says
    /// (LiteLLM's); Bedrock knows Claude's and GPT-5's itself.
    pub model_max_output: Option<u32>,
    /// The built-in web search this provider may be asked for, on calls
    /// that allow it (`CallOptions::web_search`); `None`, never.
    pub web_search: Option<WebSearch>,
    /// How long a cache write lives, where the model offers a choice.
    pub cache_ttl: CacheTtl,
}

/// The lifetime Korestra asks a prompt-cache write for. Only Claude 4.5 onward
/// offers a choice (5 minutes or 1 hour); every other model keeps what its
/// provider gives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CacheTtl {
    #[default]
    OneHour,
    FiveMinutes,
}

impl std::str::FromStr for CacheTtl {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t: String = s
            .split_whitespace()
            .collect::<String>()
            .to_ascii_lowercase();
        match t.as_str() {
            "1h" | "60m" | "1hour" | "hour" | "60minutes" => Ok(CacheTtl::OneHour),
            "5m" | "5minutes" | "5min" => Ok(CacheTtl::FiveMinutes),
            _ => Err(format!("{s:?}: use 1h (the default) or 5m")),
        }
    }
}

/// How a provider's built-in web search is asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WebSearch {
    /// A Chat Completions tool type the owner named (`vercel:parallel_search`,
    /// `openrouter:web_search`); `None`, the provider's own, found on the
    /// endpoint when it names its search tools.
    pub tool: Option<&'static str>,
    /// Bedrock only: let its web search fetch pages from the open web, not
    /// only from Bedrock's index and cache.
    pub external_web_access: bool,
}

/// A setting's text kept for the life of the process (each distinct value
/// once), so options stay `Copy`.
pub fn intern(text: &str) -> &'static str {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<&'static str>>> =
        std::sync::OnceLock::new();
    let mut seen = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(known) = seen.get(text) {
        return known;
    }
    let kept: &'static str = Box::leak(text.to_string().into_boxed_str());
    seen.insert(kept);
    kept
}

/// A deliberately conservative token estimate: ASCII text at three characters
/// per token (English is closer to four, code to three), and every other
/// character as a whole token (Devanagari, CJK and emoji are dense). Budgets
/// built on it err towards smaller prompts, never towards a refused one.
pub fn estimate_tokens(text: &str) -> usize {
    let mut ascii = 0usize;
    let mut other = 0usize;
    for c in text.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    ascii.div_ceil(3) + other
}

/// Characters of ASCII-heavy text that fit in `tokens` by that estimate.
pub fn chars_for_tokens(tokens: usize) -> usize {
    tokens.saturating_mul(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// conservative for English and code (a tokenizer
    /// gives about 4 and 3 characters a token), a whole token for each
    /// character of dense scripts — never wildly low, at most about 1.4×.
    #[test]
    fn the_estimate_errs_high_but_not_wildly() {
        let english =
            "The kiln upgrade ships by the end of the month, after the audit. ".repeat(40);
        let typical = english.chars().count() / 4;
        let est = estimate_tokens(&english);
        assert!(
            est >= typical && est * 10 <= typical * 14,
            "{est} vs {typical}"
        );
        let cjk = "窯の更新は月末に出荷する".repeat(20);
        assert_eq!(estimate_tokens(&cjk), cjk.chars().count());
        assert_eq!(chars_for_tokens(estimate_tokens(&"a".repeat(300))), 300);
    }

    #[test]
    fn efforts_round_trip() {
        for e in Effort::ALL {
            assert_eq!(e.as_str().parse::<Effort>().unwrap(), e);
        }
        assert!("extreme".parse::<Effort>().is_err());
    }
}
