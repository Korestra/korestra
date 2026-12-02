// SPDX-License-Identifier: Apache-2.0
//! Which model, where, how hard it thinks, and how much it can read.
//!
//! Environment:
//!
//! | variable | meaning |
//! |---|---|
//! | `LLM_PROVIDER` / `LLM_CHAT_PROVIDER` | `openai` (OpenAI-compatible), `bedrock`, or a provider another program adds ([`add_provider`]) |
//! | `LLM_BASE_URL`, `LLM_API_KEY` | OpenAI-compatible endpoint and key |
//! | `AWS_BEARER_TOKEN_BEDROCK` (or `LLM_API_KEY`) | Bedrock API key |
//! | `BEDROCK_REGION` / `AWS_REGION` / `AWS_DEFAULT_REGION` | Bedrock region (default `us-east-1`) |
//! | `BEDROCK_ENDPOINT`, `BEDROCK_CONTROL_ENDPOINT` | host overrides |
//! | `LLM_MODEL`, `LLM_CHAT_MODEL` | extraction model; chat model (defaults to `LLM_MODEL`) |
//! | `LLM_REASONING_EFFORT`, `LLM_CHAT_REASONING_EFFORT` | none/minimal/low/medium/high/xhigh/max |
//! | `LLM_CONTEXT_TOKENS`, `LLM_CHAT_CONTEXT_TOKENS` | context window override (else Bedrock 1 000 000; OpenAI-compatible: the model list, else 256 000) |
//! | `LLM_MAX_OUTPUT_TOKENS` | answer reserve (default 8192); on Bedrock a streamed call may write this much |
//! | `LLM_TIMEOUT_SECS` | how long a call may wait for the provider; a streamed reply may go this long without a piece (default 300) |
//! | `LLM_STREAM_TIMEOUT_SECS` | the most a streamed reply may take in all (default 3600) |
//! | `LLM_CHAT_MODELS` | comma list: the only models the chat screen may pick |
//! | `LLM_CACHE_TTL` | `1h` (default) or `5m`: how long Claude 4.5 onward keeps a cache write for the project agent and other work for the project |
//! | `MY_LLM_CACHE_TTL` | the same for a person's chats and custom-agent runs: theirs, `1h` unless they chose `5m` |

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use korestra_model::bedrock::{BedrockConfig, BedrockProvider};
use korestra_model::catalog::{self, ModelInfo};
use korestra_model::openai::{OpenAiCompatConfig, OpenAiCompatProvider};
use korestra_model::{Effort, ModelService, ProviderOptions};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Distillation and conflict comparison (worker, Review button, CLI).
    Extraction,
    Chat,
}

#[derive(Clone)]
pub enum Endpoint {
    OpenAi {
        base_url: String,
        api_key: String,
    },
    Bedrock {
        region: String,
        api_key: String,
        runtime_endpoint: Option<String>,
        control_endpoint: Option<String>,
        /// `BEDROCK_MANTLE_ENDPOINT`: where GPT models search the web.
        mantle_endpoint: Option<String>,
    },
    /// An endpoint another program supplies ([`add_provider`]).
    Other(std::sync::Arc<dyn ModelEndpoint>),
}

impl PartialEq for Endpoint {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Endpoint::OpenAi {
                    base_url: a,
                    api_key: k,
                },
                Endpoint::OpenAi {
                    base_url: b,
                    api_key: l,
                },
            ) => a == b && k == l,
            (
                Endpoint::Bedrock {
                    region: a,
                    api_key: k,
                    runtime_endpoint: r,
                    control_endpoint: c,
                    mantle_endpoint: m,
                },
                Endpoint::Bedrock {
                    region: b,
                    api_key: l,
                    runtime_endpoint: s,
                    control_endpoint: d,
                    mantle_endpoint: n,
                },
            ) => a == b && k == l && r == s && c == d && m == n,
            (Endpoint::Other(a), Endpoint::Other(b)) => a.cache_key() == b.cache_key(),
            _ => false,
        }
    }
}

impl Eq for Endpoint {}

/// The model id that means "the first the endpoint lists"
/// ([`ModelEndpoint::first_listed`]).
pub const FIRST_LISTED_MODEL: &str = "";

/// A model endpoint another program supplies, chosen with `LLM_PROVIDER`
/// (or `LLM_CHAT_PROVIDER`) set to its [`ModelEndpoint::provider`].
#[async_trait::async_trait]
pub trait ModelEndpoint: Send + Sync + 'static {
    /// The value of `LLM_PROVIDER` that names it.
    fn provider(&self) -> &'static str;

    /// A cache key naming the endpoint and whose it is; never a key.
    fn cache_key(&self) -> String;

    /// The provider that calls `settings.model` on it.
    fn build(&self, settings: &LlmSettings) -> Box<dyn korestra_model::Provider>;

    /// The models it offers.
    async fn list_models(&self, timeout: Duration) -> Result<Vec<ModelInfo>, String>;

    /// What its calls cost and where that is said, when it says so itself.
    fn prices(&self) -> Option<(korestra_model::ModelPrices, &'static str)> {
        None
    }

    /// The context window when neither the settings nor its list name one.
    fn context_tokens(&self) -> u32 {
        korestra_model::DEFAULT_CONTEXT_TOKENS
    }

    /// Whether, with no model named, the first it lists answers.
    fn first_listed(&self) -> bool {
        false
    }

    /// Why its first listed model could not be found, for people.
    fn no_first_model(&self, error: &str) -> String {
        format!("the model list could not be read ({error}); choose a model")
    }

    /// How its models search the web, in words.
    fn web_search(&self) -> String {
        "the Responses API's web_search tool".into()
    }

    /// The reasoning efforts `model` takes on it.
    fn efforts(&self, _model: &str) -> Vec<String> {
        catalog::OPENAI_EFFORTS
            .iter()
            .map(|e| e.to_string())
            .collect()
    }

    /// The endpoint itself, for the program that supplies it.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Makes the endpoint a provider value names, from the settings in force.
pub type MakeEndpoint = fn() -> Result<std::sync::Arc<dyn ModelEndpoint>, String>;

static MORE_PROVIDERS: std::sync::RwLock<Vec<(&'static str, MakeEndpoint)>> =
    std::sync::RwLock::new(Vec::new());

/// Offer one more value of `LLM_PROVIDER`: `name` asks `make` for its
/// endpoint each time the settings are read.
pub fn add_provider(name: &'static str, make: MakeEndpoint) {
    if let Ok(mut more) = MORE_PROVIDERS.write() {
        if !more.iter().any(|(n, _)| *n == name) {
            more.push((name, make));
        }
    }
}

/// The providers another program added.
pub fn more_providers() -> Vec<&'static str> {
    MORE_PROVIDERS
        .read()
        .map(|m| m.iter().map(|(n, _)| *n).collect())
        .unwrap_or_default()
}

fn more_provider(name: &str) -> Option<(&'static str, MakeEndpoint)> {
    MORE_PROVIDERS
        .read()
        .ok()?
        .iter()
        .find(|(n, _)| *n == name)
        .copied()
}

// Keys never reach a log line, even through `{:?}`.
impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endpoint::OpenAi { base_url, .. } => write!(f, "OpenAi({base_url})"),
            Endpoint::Bedrock { region, .. } => write!(f, "Bedrock({region})"),
            Endpoint::Other(e) => write!(f, "Other({})", e.provider()),
        }
    }
}

impl Endpoint {
    pub fn provider(&self) -> &'static str {
        match self {
            Endpoint::OpenAi { .. } => "openai",
            Endpoint::Bedrock { .. } => "bedrock",
            Endpoint::Other(e) => e.provider(),
        }
    }

    /// Which of LiteLLM's lists prices this endpoint's models.
    fn price_hint(&self) -> crate::price_book::PriceHint {
        match self {
            Endpoint::Bedrock { .. } => crate::price_book::PriceHint::Bedrock,
            Endpoint::OpenAi { .. } | Endpoint::Other(_) => {
                crate::price_book::PriceHint::OpenAiCompatible
            }
        }
    }

    /// A cache key naming the endpoint, never the key.
    fn cache_key(&self) -> String {
        match self {
            Endpoint::OpenAi { base_url, .. } => format!("openai {base_url}"),
            Endpoint::Bedrock {
                region,
                control_endpoint,
                ..
            } => format!(
                "bedrock {region} {}",
                control_endpoint.clone().unwrap_or_default()
            ),
            Endpoint::Other(e) => e.cache_key(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmSettings {
    pub endpoint: Endpoint,
    pub model: String,
    pub effort: Option<Effort>,
    /// Context window from the environment, when set there.
    pub context_tokens: Option<u32>,
    pub max_output_tokens: Option<u32>,
    /// One hour unless set to 5 minutes: the person's `MY_LLM_CACHE_TTL` for
    /// the chat model (their turns), the project's `LLM_CACHE_TTL` otherwise.
    pub cache_ttl: korestra_model::CacheTtl,
    pub timeout: Duration,
    /// The most a streamed reply may take in all (`LLM_STREAM_TIMEOUT_SECS`).
    pub stream_timeout: Duration,
    /// Tokens one model connection may use — one agent run, one chat turn,
    /// one memory rewrite (`LLM_TOKEN_BUDGET`, `LLM_CHAT_TOKEN_BUDGET`).
    /// `None`: no limit, the default.
    pub token_budget: Option<u64>,
    /// Which settings these are — which `*_PRICE_*` variables price the model.
    pub role: Role,
}

/// US dollars per million tokens: input, output, cache read, cache write,
/// and the one-hour cache write.
const PRICE_FIELDS: [&str; 5] = [
    "INPUT",
    "OUTPUT",
    "CACHE_READ",
    "CACHE_WRITE",
    "CACHE_WRITE_1H",
];

/// `{prefix}_{INPUT|OUTPUT|CACHE_READ|CACHE_WRITE|CACHE_WRITE_1H}_PER_MTOK`. A
/// value that is not a non-negative number is an error naming the variable.
fn env_prices(prefix: &str) -> Result<korestra_model::ModelPrices, String> {
    let mut found = [None; 5];
    for (i, field) in PRICE_FIELDS.iter().enumerate() {
        let name = format!("{prefix}_{field}_PER_MTOK");
        if let Some(v) = var(&name) {
            let n = v
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .ok_or_else(|| {
                    format!("{name}={v:?} is not a price: US dollars per million tokens, e.g. 0.30")
                })?;
            found[i] = Some(n);
        }
    }
    Ok(korestra_model::ModelPrices {
        input: found[0],
        output: found[1],
        cache_read: found[2],
        cache_write: found[3],
        cache_write_1h: found[4],
    })
}

/// The owner's prices for `model`: `LLM_CHAT_PRICE_*` price the chat's
/// configured model, `LLM_PRICE_*` price `LLM_MODEL`; any other model has none.
fn owner_prices(role: Role, model: &str) -> Result<korestra_model::ModelPrices, String> {
    let mut prices = korestra_model::ModelPrices::default();
    let chat_model = var("LLM_CHAT_MODEL").or_else(|| var("LLM_MODEL"));
    if role == Role::Chat && chat_model.as_deref() == Some(model) {
        prices = env_prices("LLM_CHAT_PRICE")?;
    }
    if var("LLM_MODEL").as_deref() == Some(model) {
        prices = prices.or(env_prices("LLM_PRICE")?);
    }
    Ok(prices)
}

/// How the providers count use: 100 per token (`openai.rs`, `bedrock.rs`).
/// A count, not a price.
pub const MICROS_PER_TOKEN: u64 = 100;

/// A token budget from its setting: unset, empty, `0` or `off` is no limit.
pub fn parse_token_budget(value: Option<&str>) -> Result<Option<u64>, String> {
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if matches!(
        v.to_ascii_lowercase().as_str(),
        "0" | "off" | "none" | "unlimited"
    ) {
        return Ok(None);
    }
    v.replace('_', "")
        .parse::<u64>()
        .map(Some)
        .map_err(|_| format!("a token budget is a whole number of tokens (or off), got {v:?}"))
}

/// The model connection's allowance in its own units: no limit unless set.
pub fn budget_micros(tokens: Option<u64>) -> u64 {
    tokens.map_or(u64::MAX, |t| t.saturating_mul(MICROS_PER_TOKEN))
}

/// Whether models may use their provider's built-in web search:
/// `KORESTRA_WEB_SEARCH` = `off` never; `on` or a tool type always; unset, in
/// local mode only.
/// The provider still decides whether it offers one.
pub fn web_search_allowed(shared: bool) -> bool {
    match var("KORESTRA_WEB_SEARCH")
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("off" | "0" | "false" | "no") => false,
        Some(_) => true,
        None => !shared,
    }
}

/// The web search a provider is asked for: `None` when `KORESTRA_WEB_SEARCH` is
/// off; a tool type the owner named, or the provider's own (found on the
/// endpoint when needed); Bedrock's external fetch only when
/// `BEDROCK_WEB_SEARCH_EXTERNAL` is on.
pub fn web_search_settings() -> Option<korestra_model::WebSearch> {
    let setting = var("KORESTRA_WEB_SEARCH").map(|v| v.trim().to_string());
    let tool = match setting.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("off" | "0" | "false" | "no") => return None,
        None | Some("on" | "1" | "true" | "yes" | "auto") => None,
        Some(_) => setting.map(|t| korestra_model::intern(&t)),
    };
    let external = matches!(
        var("BEDROCK_WEB_SEARCH_EXTERNAL")
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("on" | "1" | "true" | "yes")
    );
    Some(korestra_model::WebSearch {
        tool,
        external_web_access: external,
    })
}

fn var(k: &str) -> Option<String> {
    crate::settings::var(k)
}

fn number(k: &str) -> Result<Option<u32>, String> {
    match var(k) {
        None => Ok(None),
        Some(v) => v
            .trim()
            .replace('_', "")
            .parse::<u32>()
            .map(Some)
            .map_err(|_| format!("{k} must be a whole number of tokens, got {v:?}")),
    }
}

impl LlmSettings {
    /// The configured model for a role, or `None` when no model is
    /// configured. An invalid value (unknown provider or effort) is an error,
    /// not a silent default.
    /// The endpoint the settings in force name — provider, address and key
    /// — whether or not a model is chosen yet: what a provider's model list
    /// is read from before one is picked.
    pub fn endpoint_from_env(role: Role) -> Result<Option<Endpoint>, String> {
        let chat = role == Role::Chat;
        // A named local endpoint is the whole endpoint: the cloud base URL,
        // key and provider are not used.
        let local_url = var("KORESTRA_LOCAL_MODEL_URL");
        let provider = if local_url.is_some() {
            Some("openai".to_string())
        } else if chat {
            var("LLM_CHAT_PROVIDER").or_else(|| var("LLM_PROVIDER"))
        } else {
            var("LLM_PROVIDER")
        };
        let provider = match provider.as_deref().map(|p| p.trim().to_ascii_lowercase()) {
            Some(p) if p == "openai" || p == "openai-compatible" => "openai",
            Some(p) if p == "bedrock" || p == "aws-bedrock" => "bedrock",
            Some(p) => match more_provider(&p) {
                Some((name, _)) => name,
                None => {
                    let known = ["openai", "bedrock"]
                        .into_iter()
                        .chain(more_providers())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(format!(
                        "LLM_PROVIDER={p:?} is not known: use one of {known}"
                    ));
                }
            },
            None if local_url.is_some() || var("LLM_BASE_URL").is_some() => "openai",
            None if var("AWS_BEARER_TOKEN_BEDROCK").is_some() => "bedrock",
            None => return Ok(None),
        };
        let endpoint = if let Some(url) = &local_url {
            let base_url = url.trim().trim_end_matches('/').to_string();
            let parsed = reqwest::Url::parse(&base_url)
                .map_err(|_| "KORESTRA_LOCAL_MODEL_URL is not a URL".to_string())?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err("KORESTRA_LOCAL_MODEL_URL must be http(s)".into());
            }
            Endpoint::OpenAi {
                base_url,
                api_key: var("KORESTRA_LOCAL_MODEL_KEY").unwrap_or_else(|| "local".into()),
            }
        } else {
            match provider {
                "openai" => {
                    let (Some(base_url), Some(api_key)) = (var("LLM_BASE_URL"), var("LLM_API_KEY"))
                    else {
                        return Ok(None);
                    };
                    Endpoint::OpenAi { base_url, api_key }
                }
                "bedrock" => {
                    let Some(api_key) =
                        var("AWS_BEARER_TOKEN_BEDROCK").or_else(|| var("LLM_API_KEY"))
                    else {
                        return Ok(None);
                    };
                    Endpoint::Bedrock {
                        region: var("BEDROCK_REGION")
                            .or_else(|| var("AWS_REGION"))
                            .or_else(|| var("AWS_DEFAULT_REGION"))
                            .unwrap_or_else(|| "us-east-1".into()),
                        api_key,
                        runtime_endpoint: var("BEDROCK_ENDPOINT"),
                        control_endpoint: var("BEDROCK_CONTROL_ENDPOINT"),
                        mantle_endpoint: var("BEDROCK_MANTLE_ENDPOINT"),
                    }
                }
                other => match more_provider(other) {
                    Some((_, make)) => Endpoint::Other(make()?),
                    None => return Ok(None),
                },
            }
        };
        Ok(Some(endpoint))
    }

    pub fn from_env(role: Role) -> Result<Option<Self>, String> {
        let chat = role == Role::Chat;
        let Some(endpoint) = Self::endpoint_from_env(role)? else {
            return Ok(None);
        };
        let local_url = var("KORESTRA_LOCAL_MODEL_URL");
        let model = if local_url.is_some() {
            var("KORESTRA_LOCAL_MODEL_ID")
                .or_else(|| if chat { var("LLM_CHAT_MODEL") } else { None })
                .or_else(|| var("LLM_MODEL"))
        } else if chat {
            var("LLM_CHAT_MODEL").or_else(|| var("LLM_MODEL"))
        } else {
            var("LLM_MODEL")
        };
        let model = match (model, &endpoint) {
            (Some(m), _) => m,
            // The endpoint's first model, picked when the list is read.
            (None, Endpoint::Other(e)) if e.first_listed() => FIRST_LISTED_MODEL.to_string(),
            (None, _) => return Ok(None),
        };
        let effort_var = if chat {
            var("LLM_CHAT_REASONING_EFFORT")
        } else {
            var("LLM_REASONING_EFFORT")
        };
        let effort = effort_var
            .map(|e| e.parse::<Effort>())
            .transpose()
            .map_err(|e| {
                format!(
                    "{} {e}",
                    if chat {
                        "LLM_CHAT_REASONING_EFFORT:"
                    } else {
                        "LLM_REASONING_EFFORT:"
                    }
                )
            })?;
        let context_tokens = if chat {
            number("LLM_CHAT_CONTEXT_TOKENS")?.or(number("LLM_CONTEXT_TOKENS")?)
        } else {
            number("LLM_CONTEXT_TOKENS")?
        };
        let budget_var = if chat {
            var("LLM_CHAT_TOKEN_BUDGET").or_else(|| var("LLM_TOKEN_BUDGET"))
        } else {
            var("LLM_TOKEN_BUDGET")
        };
        let token_budget = parse_token_budget(budget_var.as_deref()).map_err(|e| {
            format!(
                "{} {e}",
                if chat {
                    "LLM_CHAT_TOKEN_BUDGET:"
                } else {
                    "LLM_TOKEN_BUDGET:"
                }
            )
        })?;
        // Checked now, so a mistyped price is named at start, not ignored.
        env_prices("LLM_PRICE")?;
        env_prices("LLM_CHAT_PRICE")?;
        // A person's chats and agent runs keep their own lifetime; the project
        // agent the project's — unset is an hour, never the other's.
        let ttl_var = if chat {
            "MY_LLM_CACHE_TTL"
        } else {
            "LLM_CACHE_TTL"
        };
        let cache_ttl = var(ttl_var)
            .map(|t| t.parse::<korestra_model::CacheTtl>())
            .transpose()
            .map_err(|e| format!("{ttl_var}={e}"))?
            .unwrap_or_default();
        Ok(Some(Self {
            endpoint,
            model,
            effort,
            context_tokens,
            max_output_tokens: number("LLM_MAX_OUTPUT_TOKENS")?,
            cache_ttl,
            timeout: Duration::from_secs(crate::distill::model_timeout_secs()),
            stream_timeout: Duration::from_secs(crate::distill::stream_timeout_secs()),
            token_budget,
            role,
        }))
    }

    pub fn provider(&self) -> &'static str {
        self.endpoint.provider()
    }

    /// How the provider is asked: effort, output room, web search, caching.
    pub fn options(&self) -> ProviderOptions {
        ProviderOptions {
            effort: self.effort,
            max_output_tokens: self.max_output_tokens,
            web_search: web_search_settings(),
            // What LiteLLM's list says the model can write; Bedrock knows
            // Claude's and GPT-5's itself.
            model_max_output: crate::price_book::lookup(&self.model, self.price_hint())
                .and_then(|m| m.max_output),
            cache_ttl: self.cache_ttl,
        }
    }

    /// The service for these settings with a known context window.
    pub fn build_with_context(&self, context_tokens: u32) -> ModelService {
        let provider: Box<dyn korestra_model::Provider> = match &self.endpoint {
            Endpoint::OpenAi { base_url, api_key } => Box::new(
                OpenAiCompatProvider::new(OpenAiCompatConfig {
                    base_url: base_url.clone(),
                    api_key: api_key.clone(),
                    model: self.model.clone(),
                    timeout: self.timeout,
                })
                .with_options(self.options()),
            ),
            Endpoint::Bedrock { .. } => {
                Box::new(BedrockProvider::new(self.bedrock_config()).with_options(self.options()))
            }
            Endpoint::Other(e) => e.build(self),
        };
        // No limit unless the owner sets one.
        let mut service = ModelService::new(provider, budget_micros(self.token_budget))
            .with_call_timeout(self.timeout)
            .with_stream_timeout(self.stream_timeout)
            .with_context_window(context_tokens);
        if let Some(max) = self.max_output_tokens {
            service = service.with_max_output_tokens(max);
        }
        if let Some((prices, source)) = self.own_prices() {
            return service.with_prices(prices, source);
        }
        let owner = owner_prices(self.role, &self.model).unwrap_or_default();
        if !owner.is_empty() {
            service = service.with_prices(owner, "settings");
        } else if let Some(listed) = self.litellm_prices() {
            service = service.with_prices(listed, "litellm");
        }
        service
    }

    /// What the endpoint itself says its calls cost.
    fn own_prices(&self) -> Option<(korestra_model::ModelPrices, &'static str)> {
        match &self.endpoint {
            Endpoint::Other(e) => e.prices(),
            _ => None,
        }
    }

    /// The endpoint's first listed model, when none was chosen and it
    /// answers with its first ([`ModelEndpoint::first_listed`]).
    pub async fn resolve_first_model(self) -> Result<Self, String> {
        let Endpoint::Other(endpoint) = &self.endpoint else {
            return Ok(self);
        };
        if !endpoint.first_listed() || self.model != FIRST_LISTED_MODEL {
            return Ok(self);
        }
        let listed = list_models(&self.endpoint)
            .await
            .map_err(|e| endpoint.no_first_model(&e))?;
        let first = listed
            .into_iter()
            .next()
            .ok_or("the endpoint lists no model; choose one")?;
        Ok(Self {
            model: first.id,
            ..self
        })
    }

    fn price_hint(&self) -> crate::price_book::PriceHint {
        self.endpoint.price_hint()
    }

    /// This model's prices in LiteLLM's list (`price_book`), when it is loaded
    /// and has the model.
    fn litellm_prices(&self) -> Option<korestra_model::ModelPrices> {
        crate::price_book::lookup(&self.model, self.price_hint()).map(|m| m.prices)
    }

    /// The model's prices per million tokens and where they came from: the
    /// owner's settings first, field by field, then the provider's model list
    /// (cached), then LiteLLM's price list (`price_book`, downloaded at start)
    /// for what neither says — Bedrock lists no prices at all; `unknown` when
    /// none has any.
    pub async fn prices(&self) -> (korestra_model::ModelPrices, &'static str) {
        if let Some(own) = self.own_prices() {
            return own;
        }
        crate::price_book::ensure_loaded().await;
        let owner = owner_prices(self.role, &self.model).unwrap_or_default();
        let listed = list_models(&self.endpoint)
            .await
            .ok()
            .and_then(|models| models.into_iter().find(|m| m.id == self.model))
            .map(|m| m.prices)
            .unwrap_or_default();
        let from_list = self.litellm_prices().unwrap_or_default();
        let merged = owner.or(listed).or(from_list);
        let source = if merged.is_empty() {
            "unknown"
        } else if !owner.is_empty() {
            "settings"
        } else if !listed.is_empty() {
            "provider"
        } else {
            "litellm"
        };
        (merged, source)
    }

    /// Without a network call: the environment, then the provider's default.
    pub fn build(&self) -> ModelService {
        self.build_with_context(self.static_context())
    }

    fn static_context(&self) -> u32 {
        self.context_tokens.unwrap_or(match &self.endpoint {
            Endpoint::Bedrock { .. } => korestra_model::bedrock::DEFAULT_CONTEXT_TOKENS,
            Endpoint::OpenAi { .. } => korestra_model::DEFAULT_CONTEXT_TOKENS,
            Endpoint::Other(e) => e.context_tokens(),
        })
    }

    /// With the context window the provider's model list reports, when the
    /// environment does not set one (the list is cached).
    pub async fn build_resolved(&self) -> ModelService {
        let (tokens, _) = self.context_window().await;
        let (prices, source) = self.prices().await;
        self.build_with_context(tokens).with_prices(prices, source)
    }

    /// The context window and where it came from.
    pub async fn context_window(&self) -> (u32, &'static str) {
        if let Some(t) = self.context_tokens {
            return (t, "environment");
        }
        // AWS's model list gives no window: every Bedrock model is assumed
        // 1 000 000.
        if let Endpoint::Bedrock { .. } = self.endpoint {
            return (
                korestra_model::bedrock::DEFAULT_CONTEXT_TOKENS,
                "Bedrock default",
            );
        }
        if let Ok(models) = list_models(&self.endpoint).await {
            if let Some(t) = models
                .iter()
                .find(|m| m.id == self.model)
                .and_then(|m| m.context_tokens)
            {
                return (t, "model list");
            }
        }
        if let Endpoint::Other(e) = &self.endpoint {
            return (e.context_tokens(), "default");
        }
        (korestra_model::DEFAULT_CONTEXT_TOKENS, "default")
    }

    pub fn bedrock_config(&self) -> BedrockConfig {
        match &self.endpoint {
            Endpoint::Bedrock {
                region,
                api_key,
                runtime_endpoint,
                control_endpoint,
                mantle_endpoint,
            } => BedrockConfig {
                region: region.clone(),
                api_key: api_key.clone(),
                model: self.model.clone(),
                timeout: self.timeout,
                runtime_endpoint: runtime_endpoint.clone(),
                control_endpoint: control_endpoint.clone(),
                mantle_endpoint: mantle_endpoint.clone(),
            },
            Endpoint::OpenAi { .. } | Endpoint::Other(_) => {
                unreachable!("bedrock_config on an endpoint that is not Bedrock")
            }
        }
    }

    pub fn with_model(&self, model: &str) -> Self {
        Self {
            model: model.to_string(),
            // An override for one model is not an override for another.
            context_tokens: if model == self.model {
                self.context_tokens
            } else {
                None
            },
            ..self.clone()
        }
    }

    pub fn with_effort(&self, effort: Option<Effort>) -> Self {
        Self {
            effort,
            ..self.clone()
        }
    }

    /// How this model may search the web, in words.
    pub fn web_search_note(&self) -> String {
        let Some(search) = web_search_settings() else {
            return "off (KORESTRA_WEB_SEARCH=off)".into();
        };
        let how = match &self.endpoint {
            Endpoint::Bedrock { .. }
                if korestra_model::bedrock::searches_on_mantle(&self.model) =>
            {
                format!(
                    "Bedrock's web search on bedrock-mantle ({})",
                    if search.external_web_access {
                        "open web allowed: BEDROCK_WEB_SEARCH_EXTERNAL=on"
                    } else {
                        "Bedrock's index and cache only"
                    }
                )
            }
            Endpoint::Bedrock { .. } => {
                return "not offered: Bedrock gives web search to GPT 5.4 onward only".into()
            }
            Endpoint::Other(e) => e.web_search(),
            Endpoint::OpenAi { .. } if korestra_model::responses::uses_responses(&self.model) => {
                "the Responses API's web_search tool".into()
            }
            Endpoint::OpenAi { .. } => match search.tool {
                Some(t) => format!("tool {t}"),
                None => "web_search, else a search tool the endpoint names".into(),
            },
        };
        format!(
            "{how} — chat, and the project agent where it looks everywhere; unset \
             KORESTRA_WEB_SEARCH: local mode only"
        )
    }

    /// "glm-5.3-flash (openai, effort high)".
    pub fn describe(&self) -> String {
        let budget = self
            .token_budget
            .map(|t| format!(", token budget {t}"))
            .unwrap_or_default();
        match self.effort {
            Some(e) => format!("{} ({}, effort {e}{budget})", self.model, self.provider()),
            None => format!("{} ({}{budget})", self.model, self.provider()),
        }
    }
}

// ---------------------------------------------------------------------------
// Model lists, cached
// ---------------------------------------------------------------------------

const CATALOG_TTL: Duration = Duration::from_secs(600);

type CatalogCache = Mutex<BTreeMap<String, (Instant, Vec<ModelInfo>)>>;

fn cache() -> &'static CatalogCache {
    static CACHE: std::sync::OnceLock<CatalogCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Fetch the endpoint's models directly from the provider and refresh the
/// ten-minute cache on success.
async fn fetch_models(endpoint: &Endpoint) -> Result<Vec<ModelInfo>, String> {
    let key = endpoint.cache_key();
    let timeout = Duration::from_secs(20);
    let models = match endpoint {
        Endpoint::OpenAi { base_url, api_key } => {
            catalog::list_openai(base_url, api_key, timeout).await?
        }
        Endpoint::Bedrock {
            region,
            api_key,
            runtime_endpoint,
            control_endpoint,
            mantle_endpoint,
        } => {
            catalog::list_bedrock(&BedrockConfig {
                region: region.clone(),
                api_key: api_key.clone(),
                model: String::new(),
                timeout,
                runtime_endpoint: runtime_endpoint.clone(),
                control_endpoint: control_endpoint.clone(),
                mantle_endpoint: mantle_endpoint.clone(),
            })
            .await?
        }
        Endpoint::Other(e) => e.list_models(timeout).await?,
    };
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, (Instant::now(), models.clone()));
    Ok(models)
}

/// The endpoint's models (cached for ten minutes).
pub async fn list_models(endpoint: &Endpoint) -> Result<Vec<ModelInfo>, String> {
    let key = endpoint.cache_key();
    if let Some((at, models)) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        if at.elapsed() < CATALOG_TTL {
            return Ok(models.clone());
        }
    }
    fetch_models(endpoint).await
}

/// Drop a cached model list (`Endpoint::cache_key`): a person connected or
/// disconnected their plan.
pub fn forget_models(key: &str) {
    if let Ok(mut c) = cache().lock() {
        c.remove(key);
    }
}

/// `LLM_CHAT_MODELS`: when set, the only models chat may use.
fn chat_allow_list() -> Option<Vec<String>> {
    var("LLM_CHAT_MODELS").map(|v| {
        v.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// A model's prices in LiteLLM's list; none when it is not loaded or lacks it.
fn listed_price(model: &str, hint: crate::price_book::PriceHint) -> korestra_model::ModelPrices {
    crate::price_book::lookup(model, hint)
        .map(|m| m.prices)
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelChoice {
    pub id: String,
    pub label: Option<String>,
    pub context_tokens: Option<u32>,
    pub efforts: Vec<String>,
    /// US dollars per million tokens: as the provider lists them, else as
    /// LiteLLM's list has them.
    pub prices: korestra_model::ModelPrices,
    /// The kinds of files it reads besides text — `image`, `audio`, `video`,
    /// `pdf`.
    pub inputs: Vec<&'static str>,
    /// The most it writes in one reply: the provider's list, else LiteLLM's.
    pub max_output_tokens: Option<u32>,
}

/// A listed model as a screen offers it: the provider's name, window, most
/// it writes, efforts and prices (the provider's, else LiteLLM's).
fn choice_of(m: ModelInfo, hint: crate::price_book::PriceHint) -> ModelChoice {
    let litellm = crate::price_book::lookup(&m.id, hint);
    ModelChoice {
        prices: m
            .prices
            .or(litellm.as_ref().map(|l| l.prices).unwrap_or_default()),
        inputs: crate::chat_attachments::inputs_of(&crate::chat_attachments::takes_of(
            &m.id,
            Some(&m),
            hint,
        )),
        max_output_tokens: m.max_output_tokens.or(litellm.and_then(|l| l.max_output)),
        id: m.id,
        label: m.label,
        context_tokens: m.context_tokens,
        efforts: m.efforts,
    }
}

/// A model's name as its provider lists it, from any list read in the last
/// ten minutes; `None` when none has it.
pub fn model_label(id: &str) -> Option<String> {
    let cache = cache().lock().ok()?;
    cache
        .values()
        .flat_map(|(_, models)| models.iter())
        .find(|m| m.id == id)
        .and_then(|m| m.label.clone())
}

/// A model's name for people: the provider's, else its id made readable
/// (`x-ai/grok-4.7` → `Grok 4.7`).
pub fn display_name(id: &str) -> String {
    model_label(id).unwrap_or_else(|| readable_model_id(id))
}

/// An id made readable when no list names it: the maker's prefix, a region
/// or inference profile, a date and a version suffix dropped, words
/// capitalized.
pub fn readable_model_id(id: &str) -> String {
    let free = id.ends_with(":free");
    let mut name = id
        .trim_end_matches(":free")
        .rsplit('/')
        .next()
        .unwrap_or(id)
        .to_string();
    // Bedrock: `us.anthropic.claude-opus-4-5-20251101-v1:0`.
    for region in ["us.", "eu.", "apac.", "global.", "jp.", "au."] {
        if let Some(rest) = name.strip_prefix(region) {
            name = rest.to_string();
        }
    }
    if let Some((maker, rest)) = name.split_once('.') {
        if !maker.chars().any(|c| c.is_ascii_digit()) && !rest.is_empty() {
            name = rest.to_string();
        }
    }
    // A trailing version suffix (`-v1:0`, `-v2`), never a name's `-v4.1`.
    if let Some(i) = name.rfind("-v") {
        let rest = &name[i + 2..];
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == ':') {
            name.truncate(i);
        }
    }
    let words: Vec<String> = name
        .split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        // A date (20251101) says nothing a person needs.
        .filter(|w| !(w.len() == 8 && w.chars().all(|c| c.is_ascii_digit())))
        .map(|w| {
            // A short word with no vowel is an initialism (gpt, vl, glm).
            if w.len() <= 3
                && w.chars().all(|c| c.is_ascii_alphabetic())
                && !w.chars().any(|c| "aeiouAEIOU".contains(c))
            {
                return w.to_ascii_uppercase();
            }
            let mut c = w.chars();
            match c.next() {
                Some(f) if f.is_ascii_alphabetic() => {
                    f.to_uppercase().collect::<String>() + c.as_str()
                }
                Some(f) => f.to_string() + c.as_str(),
                None => String::new(),
            }
        })
        .collect();
    // "Opus 4 5" → "Opus 4.5": two numbers in a row are one version.
    let mut out: Vec<String> = Vec::new();
    for w in words {
        let both_numbers = out.last().is_some_and(|p| {
            p.chars().all(|c| c.is_ascii_digit()) && w.chars().all(|c| c.is_ascii_digit())
        });
        if both_numbers && w.len() <= 2 {
            let last = out.pop().unwrap_or_default();
            out.push(format!("{last}.{w}"));
        } else {
            out.push(w);
        }
    }
    let name = out.join(" ");
    if free {
        format!("{name} (free)")
    } else {
        name
    }
}

/// What the chat screen may offer.
#[derive(Debug, Clone, Serialize)]
pub struct ChatModels {
    pub configured: bool,
    pub provider: Option<&'static str>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub models: Vec<ModelChoice>,
    /// Why the list is short (list failed, allow-list), or that the
    /// configured model is not on it.
    pub note: Option<String>,
    /// Whether the provider's list has the configured model; `None` when the
    /// list could not be read.
    pub default_offered: Option<bool>,
    /// The listed model closest to the configured one, when it is missing.
    pub suggestion: Option<String>,
    /// Longest chat message and largest attached file the server takes.
    pub message_chars: usize,
    pub upload_max_bytes: usize,
    /// Whose model it is: `project`, `organization`, `environment`, or what
    /// the settings in force say ([`crate::settings::SettingsSource::model_source`]).
    pub source: &'static str,
    /// What the settings in force add ([`crate::settings::SettingsSource::model_notes`]).
    #[serde(flatten)]
    pub more: serde_json::Map<String, serde_json::Value>,
}

/// What the settings in force add to the description of the chat models.
fn notes() -> serde_json::Map<String, serde_json::Value> {
    crate::settings::current_source()
        .map(|s| s.model_notes())
        .unwrap_or_default()
}

/// Ids compared the way people mistype them: case, dots, dashes and
/// underscores ignored.
fn squash(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur.push((prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The listed id a missing model most likely meant: the same id ignoring
/// punctuation and case, else the closest within two edits.
pub fn suggest_model(wanted: &str, listed: &[&str]) -> Option<String> {
    let w = squash(wanted);
    if let Some(hit) = listed.iter().find(|id| squash(id) == w) {
        return Some(hit.to_string());
    }
    listed
        .iter()
        .map(|id| (edit_distance(&w, &squash(id)), *id))
        .filter(|(d, _)| *d <= 2)
        .min_by_key(|(d, _)| *d)
        .map(|(_, id)| id.to_string())
}

/// What to tell a person whose configured model the provider does not offer.
pub fn not_offered_note(model: &str, _variable: &str, suggestion: Option<&str>) -> String {
    let hint = suggestion
        .map(|s| format!(" — did you mean '{s}'?"))
        .unwrap_or_default();
    format!(
        "'{model}' is not offered by the endpoint{hint}; pick another model or update the \
         configured model in Settings"
    )
}

/// Whether `settings.model` is on its provider's list (cached), and what is
/// closest when it is not. `(None, None)` when the list cannot be read.
pub async fn availability(settings: &LlmSettings) -> (Option<bool>, Option<String>) {
    match list_models(&settings.endpoint).await {
        Ok(listed) if !listed.is_empty() => {
            let ids: Vec<&str> = listed.iter().map(|m| m.id.as_str()).collect();
            if ids.contains(&settings.model.as_str()) {
                (Some(true), None)
            } else {
                (Some(false), suggest_model(&settings.model, &ids))
            }
        }
        _ => (None, None),
    }
}

/// For a chat reply that failed: when the model it used is not on the chat
/// provider's list, say so (with a suggestion).
pub async fn chat_model_missing(model: &str) -> Option<String> {
    let settings = LlmSettings::from_env(Role::Chat).ok().flatten()?;
    let settings = settings.with_model(model);
    match availability(&settings).await {
        (Some(false), suggestion) => Some(not_offered_note(
            model,
            "LLM_CHAT_MODEL (or LLM_MODEL)",
            suggestion.as_deref(),
        )),
        _ => None,
    }
}

pub async fn chat_models() -> ChatModels {
    let settings = match LlmSettings::from_env(Role::Chat) {
        Ok(Some(s)) => s,
        Ok(None) => {
            let source = crate::settings::model_source();
            return ChatModels {
                configured: false,
                provider: None,
                default_model: None,
                default_effort: None,
                models: vec![],
                note: Some(
                    crate::settings::missing_model()
                        .map(|m| m.note)
                        .unwrap_or_else(|| "No chat model is configured.".into()),
                ),
                default_offered: None,
                suggestion: None,
                message_chars: crate::chat::max_message_chars(),
                upload_max_bytes: crate::chat_attachments::max_upload_bytes(),
                source,
                more: notes(),
            };
        }
        Err(e) => {
            return ChatModels {
                configured: false,
                provider: None,
                default_model: None,
                default_effort: None,
                models: vec![],
                note: Some(e),
                default_offered: None,
                suggestion: None,
                message_chars: crate::chat::max_message_chars(),
                upload_max_bytes: crate::chat_attachments::max_upload_bytes(),
                source: crate::settings::model_source(),
                more: notes(),
            }
        }
    };
    // The plan's first model when none was chosen; a list that cannot be read
    // is said below.
    let settings = match settings.clone().resolve_first_model().await {
        Ok(s) => s,
        // A plan with no model to offer (not connected, or its list unread).
        Err(e) => {
            return ChatModels {
                configured: false,
                provider: Some(settings.provider()),
                default_model: None,
                default_effort: None,
                models: vec![],
                note: Some(e),
                default_offered: None,
                suggestion: None,
                message_chars: crate::chat::max_message_chars(),
                upload_max_bytes: crate::chat_attachments::max_upload_bytes(),
                source: crate::settings::model_source(),
                more: notes(),
            };
        }
    };
    let mut note = None;
    let listed = match list_models(&settings.endpoint).await {
        Ok(m) => m,
        Err(e) => {
            note = Some(format!(
                "The provider's model list could not be read ({e}); only the configured model is offered."
            ));
            vec![]
        }
    };
    let listed_ids: Vec<String> = listed.iter().map(|m| m.id.clone()).collect();
    let allow = chat_allow_list();
    crate::price_book::ensure_loaded().await;
    let hint = settings.price_hint();
    let mut models: Vec<ModelChoice> = listed
        .into_iter()
        .filter(|m| {
            allow
                .as_ref()
                .is_none_or(|a| a.contains(&m.id) || m.id == settings.model)
        })
        // A chat is answered in text: music and speech models are not
        // offered (the configured one always is).
        .filter(|m| m.writes_text() || m.id == settings.model)
        // The provider's price, else LiteLLM's.
        .map(|m| choice_of(m, hint))
        .collect();
    // The configured model is offered only if the provider lists it: listing
    // a missing one hid a typo while every question failed with a 404.
    let mut default_offered = None;
    let mut suggestion = None;
    if !listed_ids.is_empty() {
        let ids: Vec<&str> = listed_ids.iter().map(String::as_str).collect();
        let offered = ids.contains(&settings.model.as_str());
        default_offered = Some(offered);
        if !offered {
            suggestion = suggest_model(&settings.model, &ids);
            note = Some(not_offered_note(
                &settings.model,
                "LLM_CHAT_MODEL (or LLM_MODEL)",
                suggestion.as_deref(),
            ));
        }
    } else if !models.iter().any(|m| m.id == settings.model) {
        models.insert(
            0,
            ModelChoice {
                id: settings.model.clone(),
                label: None,
                context_tokens: settings.context_tokens,
                efforts: match &settings.endpoint {
                    Endpoint::Bedrock { .. } => {
                        korestra_model::bedrock::efforts_for(&settings.model)
                            .into_iter()
                            .map(str::to_string)
                            .collect()
                    }
                    Endpoint::OpenAi { .. } => catalog::OPENAI_EFFORTS
                        .iter()
                        .map(|e| e.to_string())
                        .collect(),
                    Endpoint::Other(e) => e.efforts(&settings.model),
                },
                prices: listed_price(&settings.model, hint),
                inputs: crate::chat_attachments::inputs_of(&crate::chat_attachments::takes_of(
                    &settings.model,
                    None,
                    hint,
                )),
                max_output_tokens: crate::price_book::lookup(&settings.model, hint)
                    .and_then(|l| l.max_output),
            },
        );
    }
    if allow.is_some() && note.is_none() {
        note = Some("Limited to the models configured for chat.".into());
    }
    ChatModels {
        configured: true,
        provider: Some(settings.provider()),
        default_model: Some(settings.model.clone()),
        default_effort: settings.effort.map(|e| e.as_str().to_string()),
        models,
        note,
        default_offered,
        suggestion,
        message_chars: crate::chat::max_message_chars(),
        upload_max_bytes: crate::chat_attachments::max_upload_bytes(),
        source: crate::settings::model_source(),
        more: notes(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChatModelError {
    /// The settings in force name no model and refuse the turn
    /// ([`crate::settings::MissingModel`]).
    #[error("{note}")]
    Required { code: &'static str, note: String },
    #[error("model {0:?} is not offered for chat")]
    NotOffered(String),
    #[error("{0}")]
    BadEffort(String),
    #[error("model configuration: {0}")]
    Config(String),
}

/// The chat model for one message: the configured one, or the one the person
/// picked — which must be on the offered list. `Ok(None)`: no model at all.
pub async fn chat_model(
    requested_model: Option<&str>,
    requested_effort: Option<&str>,
) -> Result<Option<(ModelService, LlmSettings)>, ChatModelError> {
    let Some(mut settings) = LlmSettings::from_env(Role::Chat).map_err(ChatModelError::Config)?
    else {
        if let Some(crate::settings::MissingModel {
            note,
            refuse: Some(code),
        }) = crate::settings::missing_model()
        {
            return Err(ChatModelError::Required { code, note });
        }
        return Ok(None);
    };
    settings = settings
        .resolve_first_model()
        .await
        .map_err(ChatModelError::Config)?;
    if let Some(effort) = requested_effort.map(str::trim).filter(|e| !e.is_empty()) {
        let effort = if effort == "default" {
            None
        } else {
            Some(
                effort
                    .parse::<Effort>()
                    .map_err(ChatModelError::BadEffort)?,
            )
        };
        settings = settings.with_effort(effort);
    }
    if let Some(model) = requested_model.map(str::trim).filter(|m| !m.is_empty()) {
        if model != settings.model {
            let offered = chat_models().await;
            if !offered.models.iter().any(|m| m.id == model) {
                return Err(ChatModelError::NotOffered(model.to_string()));
            }
            settings = settings.with_model(model);
        }
    }
    // Two attempts, not three: someone is waiting, and a failed call falls
    // back to the extractive answer rather than to silence.
    let service = settings.build_resolved().await.with_max_attempts(2);
    Ok(Some((service, settings)))
}

/// The extraction model with its context window resolved.
pub async fn extraction_model() -> Result<Option<(ModelService, LlmSettings)>, String> {
    let Some(settings) = LlmSettings::from_env(Role::Extraction)? else {
        return Ok(None);
    };
    let settings = settings.resolve_first_model().await?;
    Ok(Some((settings.build_resolved().await, settings)))
}

// ---------------------------------------------------------------------------
// Route
// ---------------------------------------------------------------------------

use axum::extract::State;
use axum::Json;

use crate::caller::{ApiError, Caller};
use crate::AppState;

/// `GET /api/v1/models` — the chat models this deployment offers. Names and
/// context sizes only; never a key or an endpoint's credentials.
pub async fn list_chat_models(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<ChatModels>, ApiError> {
    state
        .authorize(
            &caller,
            None,
            korestra_domain::authz::Action::ReadProjectMetadata,
        )
        .await?;
    // A person sees the models of their own turns.
    match state.pg.as_ref() {
        Some(pool) => Ok(Json(
            crate::chat::as_person(pool, caller.context, chat_models()).await,
        )),
        None => Ok(Json(chat_models().await)),
    }
}

/// The model in force in the current scope: provider and model ids, or why
/// none can be used. Never a key.
pub fn model_summary() -> serde_json::Value {
    let chat = LlmSettings::from_env(Role::Chat).ok().flatten();
    match LlmSettings::from_env(Role::Extraction) {
        Ok(Some(s)) => serde_json::json!({
            "configured": true,
            "provider": s.provider(),
            "model": s.model,
            "chat_model": chat.map(|c| c.model),
        }),
        Ok(None) => serde_json::json!({"configured": false}),
        Err(e) => serde_json::json!({"configured": false, "problem": e}),
    }
}

/// `POST /api/v1/projects/{id}/model/test` — the provider's models for the
/// project's own model, and whether its model is one of them.
pub async fn test_project_model(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    use axum::http::StatusCode;
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(id)),
            korestra_domain::authz::Action::ManageProjectSettings,
        )
        .await?;
    let failed = |code: StatusCode, error: &str, detail: String| {
        (
            code,
            Json(serde_json::json!({"error": error, "detail": detail})),
        )
    };
    let pool = state.pg.as_ref().ok_or_else(|| {
        failed(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_database",
            "no ledger database".into(),
        )
    })?;
    let scope = crate::settings::project_model_scope(
        pool,
        *caller.context.tenant_id.as_uuid(),
        id,
        state.shared.is_some(),
    )
    .await
    .map_err(|e| failed(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?;
    crate::settings::maybe_scoped(scope, model_list())
        .await
        .map(Json)
        .map_err(|(code, error, detail)| failed(code, error, detail))
}

/// The models of the model in force in the current scope (a project's own,
/// or an organization's): the provider's list with names, windows, most
/// written, efforts and prices, and whether the configured model is on it.
pub async fn model_list(
) -> Result<serde_json::Value, (axum::http::StatusCode, &'static str, String)> {
    use axum::http::StatusCode;
    let invalid = |e: String| (StatusCode::UNPROCESSABLE_ENTITY, "invalid_model", e);
    // A provider and its key with no model chosen yet: the list is what one
    // is chosen from, so it is read all the same.
    let (endpoint, model) = match LlmSettings::from_env(Role::Extraction).map_err(invalid)? {
        Some(s) => (s.endpoint, s.model),
        None => match LlmSettings::endpoint_from_env(Role::Extraction).map_err(invalid)? {
            Some(endpoint) => (endpoint, String::new()),
            None => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "no_model",
                    "No provider is set yet: choose where the model comes from and give its \
                     key first."
                        .into(),
                ))
            }
        },
    };
    let mut out = serde_json::json!({
        "provider": endpoint.provider(),
        "model": model,
    });
    match fetch_models(&endpoint).await {
        Ok(models) => {
            let listed = models.iter().any(|m| m.id == model);
            crate::price_book::ensure_loaded().await;
            let hint = endpoint.price_hint();
            out["ok"] = serde_json::json!(true);
            out["model_listed"] = serde_json::json!(listed || model.is_empty());
            if !model.is_empty() {
                out["model_label"] = serde_json::json!(display_name(&model));
            }
            let mut choices: Vec<ModelChoice> = models
                .into_iter()
                .filter(|m| m.writes_text())
                .map(|m| choice_of(m, hint))
                .collect();
            choices.sort_by_key(|c| {
                c.label
                    .clone()
                    .unwrap_or_else(|| c.id.clone())
                    .to_lowercase()
            });
            out["models"] = serde_json::json!(choices);
        }
        Err(e) => {
            out["ok"] = serde_json::json!(false);
            out["models"] = serde_json::json!([]);
            out["problem"] = serde_json::json!(format!(
                "The provider did not answer with its model list: {e}"
            ));
        }
    }
    Ok(out)
}

/// `POST /api/v1/projects/{id}/model/local-test` — `GET {url}/models`.
pub async fn test_local_endpoint(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    use axum::http::StatusCode;
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(id)),
            korestra_domain::authz::Action::ManageProjectSettings,
        )
        .await?;
    let Some(url) = var("KORESTRA_LOCAL_MODEL_URL") else {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "error": "no_local_endpoint",
                "detail": "Set a local model address for this project first."
            })),
        ));
    };
    let key = var("KORESTRA_LOCAL_MODEL_KEY").unwrap_or_else(|| "local".into());
    let base = url.trim().trim_end_matches('/');
    let allow_private =
        !crate::settings::in_project_scope() || crate::settings::private_addresses_allowed();
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(korestra_exec::web::GuardedResolver {
            allow_private,
        }));
    if !allow_private {
        builder = builder.no_proxy();
    }
    let client = builder.build().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "test_failed", "detail": e.to_string()})),
        )
    })?;
    let res = client
        .get(format!("{base}/models"))
        .header("Authorization", format!("Bearer {key}"))
        .send()
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": "endpoint_unreachable",
                    "detail": e.to_string()
                })),
            )
        })?;
    let status = res.status();
    let body = res.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "error": "endpoint_refused",
                "detail": format!("{status}: {}", body.chars().take(300).collect::<String>())
            })),
        ));
    }
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
    let ids: Vec<&str> = parsed["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str())
        .collect();
    Ok(Json(serde_json::json!({
        "ok": true,
        "url": base,
        "models": ids,
    })))
}

#[cfg(test)]
mod suggest_tests {
    use super::*;

    #[test]
    fn a_mistyped_model_id_is_matched_to_the_listed_one() {
        let listed = [
            "qwen3.7-flash",
            "qwen3.8-flash",
            "glm-5.3",
            "gemini-3.8-flash",
        ];
        assert_eq!(
            suggest_model("qwen-3.7-flash", &listed).as_deref(),
            Some("qwen3.7-flash")
        );
        assert_eq!(
            suggest_model("GLM-5.3", &listed).as_deref(),
            Some("glm-5.3")
        );
        assert_eq!(
            suggest_model("gemini-3.8-flsh", &listed).as_deref(),
            Some("gemini-3.8-flash")
        );
        assert_eq!(
            suggest_model("claude-opus-5", &listed),
            None,
            "nothing close"
        );
    }
}

#[cfg(test)]
mod tests {

    /// A model's id is for picking it; elsewhere people read a name.
    #[test]
    fn model_ids_read_as_names_when_no_list_names_them() {
        assert_eq!(readable_model_id("x-ai/grok-4.7"), "Grok 4.7");
        assert_eq!(
            readable_model_id("inclusionai/ling-3.0-flash-vl:free"),
            "Ling 3.0 Flash VL (free)"
        );
        assert_eq!(
            readable_model_id("us.anthropic.claude-opus-4-5-20251101-v1:0"),
            "Claude Opus 4.5"
        );
        assert_eq!(
            readable_model_id("deepseek/deepseek-v4.1-flash"),
            "Deepseek V4.1 Flash"
        );
        assert_eq!(readable_model_id("gpt-5.6"), "GPT 5.6");
    }

    #[test]
    fn a_token_budget_is_set_only_when_the_owner_sets_one() {
        // no limit unless set.
        assert_eq!(super::parse_token_budget(None), Ok(None));
        assert_eq!(super::parse_token_budget(Some("off")), Ok(None));
        assert_eq!(super::parse_token_budget(Some("0")), Ok(None));
        assert_eq!(
            super::parse_token_budget(Some("5_000_000")),
            Ok(Some(5_000_000))
        );
        assert!(super::parse_token_budget(Some("lots")).is_err());
        assert_eq!(super::budget_micros(None), u64::MAX);
        assert_eq!(super::budget_micros(Some(1_000)), 100_000);
    }

    use super::*;

    #[test]
    fn an_endpoint_never_prints_its_key() {
        let e = Endpoint::OpenAi {
            base_url: "https://x/v1".into(),
            api_key: "sk-secret".into(),
        };
        assert!(!format!("{e:?}").contains("sk-secret"));
        let b = Endpoint::Bedrock {
            region: "us-east-1".into(),
            api_key: "bedrock-secret".into(),
            runtime_endpoint: None,
            control_endpoint: None,
            mantle_endpoint: None,
        };
        assert!(!format!("{b:?}").contains("bedrock-secret"));
    }

    fn bedrock(model: &str, context_tokens: Option<u32>) -> LlmSettings {
        LlmSettings {
            endpoint: Endpoint::Bedrock {
                region: "us-east-1".into(),
                api_key: "unused".into(),
                runtime_endpoint: Some("http://127.0.0.1:9".into()),
                control_endpoint: Some("http://127.0.0.1:9".into()),
                mantle_endpoint: Some("http://127.0.0.1:9".into()),
            },
            model: model.into(),
            effort: None,
            context_tokens,
            max_output_tokens: None,
            cache_ttl: Default::default(),
            timeout: Duration::from_secs(1),
            stream_timeout: Duration::from_secs(1),
            token_budget: None,
            role: Role::Extraction,
        }
    }

    #[tokio::test]
    async fn every_bedrock_model_assumes_a_one_million_token_window() {
        for model in [
            "us.anthropic.claude-opus-5",
            "openai.gpt-oss-120b-1:0",
            "amazon.nova-2-lite-v1:0",
            "openai.gpt-6-mini",
        ] {
            let s = bedrock(model, None);
            assert_eq!(s.build().context_window(), 1_000_000, "{model}");
            assert_eq!(
                s.context_window().await,
                (1_000_000, "Bedrock default"),
                "{model}"
            );
        }
        // The environment still wins.
        let s = bedrock("us.anthropic.claude-opus-5", Some(200_000));
        assert_eq!(s.build().context_window(), 200_000);
        assert_eq!(s.context_window().await, (200_000, "environment"));
    }
}
