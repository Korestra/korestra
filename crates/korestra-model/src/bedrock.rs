// SPDX-License-Identifier: Apache-2.0
//! Amazon Bedrock through an API key.
//!
//! A Bedrock API key authenticates like a static bearer token:
//! `Authorization: Bearer <key>` on the Bedrock Runtime `Converse` operation
//! and on the control-plane list operations (AWS docs, "Use an Amazon Bedrock
//! API key"). OpenAI's GPT-5 onward go through the Responses API on the same
//! endpoint (`/openai/v1/responses`), the only API through which Bedrock
//! caches them, falling back to Converse.
//! Transport only, like the OpenAI-compatible adapter: it sends a
//! bounded conversation and returns text; all validation stays in
//! `ModelService`. Chat streams: Converse through `ConverseStream` (AWS
//! event-stream frames) and the Responses API with `stream: true`; the
//! model's reasoning text goes to the stream sink only, never into the reply.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::openai::transport_failure;
use crate::{
    AgentMessage, Effort, Provider, ProviderFailure, ProviderOptions, ProviderResponse,
    StreamEvent, StreamSink,
};

#[derive(Debug, Clone)]
pub struct BedrockConfig {
    pub region: String,
    /// The Bedrock API key (`AWS_BEARER_TOKEN_BEDROCK`). Never logged.
    pub api_key: String,
    /// A model id or an inference-profile id (`us.anthropic.claude-…`).
    pub model: String,
    pub timeout: Duration,
    /// `https://bedrock-runtime.{region}.amazonaws.com` unless overridden
    /// (VPC endpoint, tests).
    pub runtime_endpoint: Option<String>,
    /// `https://bedrock.{region}.amazonaws.com` unless overridden.
    pub control_endpoint: Option<String>,
    /// `https://bedrock-mantle.{region}.api.aws` unless overridden: where
    /// the Responses API offers web search to GPT models.
    pub mantle_endpoint: Option<String>,
}

impl BedrockConfig {
    pub fn runtime_base(&self) -> String {
        self.runtime_endpoint
            .clone()
            .unwrap_or_else(|| format!("https://bedrock-runtime.{}.amazonaws.com", self.region))
            .trim_end_matches('/')
            .to_string()
    }

    pub fn mantle_base(&self) -> String {
        self.mantle_endpoint
            .clone()
            .unwrap_or_else(|| format!("https://bedrock-mantle.{}.api.aws", self.region))
            .trim_end_matches('/')
            .to_string()
    }

    pub fn control_base(&self) -> String {
        self.control_endpoint
            .clone()
            .unwrap_or_else(|| format!("https://bedrock.{}.amazonaws.com", self.region))
            .trim_end_matches('/')
            .to_string()
    }
}

/// Percent-encode a model id for a URL path segment (ids carry `:`, ARNs `/`).
pub(crate) fn encode_segment(id: &str) -> String {
    let mut out = String::new();
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The model family, from a model id, an inference-profile id or an ARN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// Claude with adaptive thinking; `can_disable` for the ones that also
    /// accept `thinking: disabled`; which of xhigh/max they accept.
    ClaudeAdaptive {
        can_disable: bool,
        xhigh: bool,
        max: bool,
    },
    /// Claude with extended thinking (a fixed `budget_tokens`).
    ClaudeBudget,
    /// Claude without thinking.
    ClaudeNoThinking,
    GptOss,
    Gpt5,
    /// GPT-6: efforts up to xhigh and max (AWS model card).
    Gpt6,
    Nova2,
    /// Any other model (DeepSeek, Qwen, Kimi, Mistral, …): AWS documents no
    /// reasoning control for it, so it is asked the way gpt-oss is
    /// (`reasoning_effort`) and a refusal drops the field for good.
    Other,
}

/// The id without region prefix or ARN wrapping: `anthropic.claude-opus-5`.
pub fn base_model_id(id: &str) -> String {
    let id = id.rsplit('/').next().unwrap_or(id);
    let lower = id.to_ascii_lowercase();
    for prefix in [
        "us-gov.", "us.", "eu.", "apac.", "global.", "jp.", "au.", "ca.",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return rest.to_string();
        }
    }
    lower
}

/// Parse `(tier, major, minor)` for a modern `anthropic.claude-<tier>-<major>[-<minor>]...`
/// id (after stripping `anthropic.claude-` and normalizing `.` to `-`).
fn claude_tier_version(claude: &str) -> (&str, Option<(u32, u32)>) {
    let words: Vec<&str> = claude.split('-').collect();
    let tier = words.first().copied().unwrap_or("");
    let number = |i: usize| {
        words
            .get(i)
            .and_then(|w| w.split(':').next())
            // A date (`20250514`) or `v1` is not a version number.
            .filter(|w| w.len() <= 2)
            .and_then(|w| w.parse::<u32>().ok())
    };
    let version = number(1).map(|major| (major, number(2).unwrap_or(0)));
    (tier, version)
}

pub fn family(model_id: &str) -> Family {
    let id = base_model_id(model_id);
    if let Some(claude) = id.strip_prefix("anthropic.claude-") {
        let normalized = claude.replace('.', "-");
        let adaptive = |can_disable: bool, xhigh: bool, max: bool| Family::ClaudeAdaptive {
            can_disable,
            xhigh,
            max,
        };
        // Closed historical models first so future Claude versions and lineages
        // default to adaptive thinking without requiring a code change.
        if normalized.starts_with("3-7-") {
            return Family::ClaudeBudget;
        }
        if normalized.starts_with("v")
            || normalized.starts_with("instant")
            || normalized.starts_with("1-")
            || normalized.starts_with("2-")
            || normalized.starts_with("3-")
        {
            return Family::ClaudeNoThinking;
        }
        return match claude_tier_version(&normalized) {
            ("opus" | "sonnet" | "haiku", Some(v)) if v < (4, 6) => Family::ClaudeBudget,
            // `xhigh` arrived with Opus 4.7.
            ("opus" | "sonnet", Some((4, 6))) => adaptive(true, false, true),
            // Earlier adaptive Claude models that accepted `thinking: disabled`.
            ("opus" | "sonnet", Some((4, 7) | (4, 8) | (5, 0))) => adaptive(true, true, true),
            ("haiku", Some(v)) if v <= (5, 5) => adaptive(true, true, true),
            // Opus/Sonnet 5.5+, Fable, Mythos, and any future Claude model or
            // lineage: adaptive thinking always on.
            _ => adaptive(false, true, true),
        };
    }
    if id.starts_with("openai.gpt-oss") {
        return Family::GptOss;
    }
    if let Some((major, _)) = crate::responses::gpt_version(&id) {
        if major == 5 {
            return Family::Gpt5;
        }
        if major >= 6 {
            return Family::Gpt6;
        }
    }
    if id.starts_with("amazon.nova-2") {
        return Family::Nova2;
    }
    Family::Other
}

/// The most a model writes in one reply, thinking included, as its maker
/// documents it; `None` when Korestra does not know it.
pub fn max_output(model_id: &str) -> Option<u32> {
    match family(model_id) {
        // Claude 5, Opus 4.6–4.8, Sonnet 4.6.
        Family::ClaudeAdaptive { .. } => Some(128_000),
        Family::ClaudeBudget => {
            let id = base_model_id(model_id);
            let claude = id.strip_prefix("anthropic.claude-").unwrap_or("");
            if claude.starts_with("opus-4") && !claude.starts_with("opus-4-5") {
                Some(32_000)
            } else {
                Some(64_000)
            }
        }
        Family::Gpt5 => Some(128_000),
        _ => None,
    }
}

/// The efforts that mean something for this model on Bedrock.
pub fn efforts_for(model_id: &str) -> Vec<&'static str> {
    match family(model_id) {
        Family::ClaudeAdaptive {
            can_disable,
            xhigh,
            max,
        } => {
            let mut v = Vec::new();
            if can_disable {
                v.push("none");
            }
            v.extend(["low", "medium", "high"]);
            if xhigh {
                v.push("xhigh");
            }
            if max {
                v.push("max");
            }
            v
        }
        Family::ClaudeBudget | Family::Gpt5 | Family::Nova2 => {
            vec!["none", "low", "medium", "high"]
        }
        Family::Gpt6 => vec!["none", "low", "medium", "high", "xhigh", "max"],
        Family::GptOss | Family::Other => vec!["low", "medium", "high"],
        Family::ClaudeNoThinking => vec![],
    }
}

/// The context window assumed for every Bedrock model: AWS's model list gives
/// none.
/// `LLM_CONTEXT_TOKENS` overrides it; a model
/// whose real window is smaller answers "too long", and the prompt is
/// shortened or split.
pub const DEFAULT_CONTEXT_TOKENS: u32 = 1_000_000;

/// Whether Bedrock takes `cachePoint` blocks for this model through Converse
/// (AWS, "Prompt caching for faster model inference": Claude 3.7 Sonnet
/// onward). Others get none through Converse (GPT-5.6 onward get Responses
/// API breakpoints instead); a refusal is also handled at the call.
pub fn explicit_cache(model_id: &str) -> bool {
    matches!(
        family(model_id),
        Family::ClaudeAdaptive { .. } | Family::ClaudeBudget
    )
}

/// What to send for a model and an effort.
#[derive(Debug, Clone, PartialEq)]
pub struct ReasoningPlan {
    pub fields: Option<Value>,
    /// Whether `temperature` may be sent.
    pub temperature: bool,
    /// `maxTokens` to send; `None` sends none.
    pub max_tokens: Option<u32>,
}

fn thinking_budget(effort: Effort) -> u32 {
    match effort {
        Effort::None | Effort::Minimal | Effort::Low => 2_048,
        Effort::Medium => 6_144,
        _ => 12_288,
    }
}

/// What to send for a call that **streams**: the same fields, with the whole
/// output allowance — `LLM_MAX_OUTPUT_TOKENS` when set (never below the
/// whole-reply plan, never above the model's maximum), else the model's
/// maximum — and never more than `room`, what the window has left.
/// A whole reply keeps
/// `reasoning_plan`: it is timed as a whole and can go quiet while it thinks.
pub fn streamed_plan(model_id: &str, options: ProviderOptions, room: Option<u32>) -> ReasoningPlan {
    let mut plan = reasoning_plan(model_id, options);
    let Some(whole) = plan.max_tokens else {
        return plan;
    };
    let max = max_output(model_id).or(options.model_max_output);
    let wanted = match (options.max_output_tokens, max) {
        (Some(set), Some(max)) => set.max(whole).min(max),
        (Some(set), None) => set.max(whole),
        (None, Some(max)) => max,
        (None, None) => whole,
    };
    plan.max_tokens = Some(match room {
        Some(left) => wanted.min(left.max(1_024)),
        None => wanted,
    });
    plan
}

pub fn reasoning_plan(model_id: &str, options: ProviderOptions) -> ReasoningPlan {
    let output = options
        .max_output_tokens
        .unwrap_or(crate::DEFAULT_OUTPUT_TOKENS);
    let fam = family(model_id);
    let claude = matches!(
        fam,
        Family::ClaudeAdaptive { .. } | Family::ClaudeBudget | Family::ClaudeNoThinking
    );
    // GPT-5 onward refuse `temperature` too, effort or not.
    let gpt = matches!(fam, Family::Gpt5 | Family::Gpt6);
    let Some(effort) = options.effort else {
        // Nothing configured: nothing sent. Claude 5 thinks adaptively by
        // default, so it still gets room and no temperature.
        return ReasoningPlan {
            fields: None,
            temperature: !claude && !gpt,
            max_tokens: Some(if matches!(fam, Family::ClaudeAdaptive { .. }) {
                output.max(16_000)
            } else {
                output
            }),
        };
    };
    let three = |e: Effort| match e {
        Effort::None | Effort::Minimal | Effort::Low => "low",
        Effort::Medium => "medium",
        _ => "high",
    };
    match fam {
        Family::ClaudeAdaptive {
            can_disable,
            xhigh,
            max,
        } => {
            if effort == Effort::None && can_disable {
                return ReasoningPlan {
                    fields: Some(json!({"thinking": {"type": "disabled"}})),
                    temperature: false,
                    max_tokens: Some(output),
                };
            }
            let level = match effort {
                Effort::None | Effort::Minimal | Effort::Low => "low",
                Effort::Medium => "medium",
                Effort::High => "high",
                Effort::XHigh if xhigh => "xhigh",
                Effort::Max if max => "max",
                Effort::XHigh | Effort::Max => "high",
            };
            ReasoningPlan {
                fields: Some(
                    json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": level}}),
                ),
                temperature: false,
                // Thinking shares the output limit; stay below the size that
                // would require streaming.
                max_tokens: Some(output.clamp(16_000, 21_000)),
            }
        }
        Family::ClaudeBudget => {
            if effort == Effort::None {
                return ReasoningPlan {
                    fields: None,
                    temperature: false,
                    max_tokens: Some(output),
                };
            }
            let budget = thinking_budget(effort);
            ReasoningPlan {
                fields: Some(json!({"thinking": {"type": "enabled", "budget_tokens": budget}})),
                temperature: false,
                max_tokens: Some(budget + output),
            }
        }
        Family::GptOss | Family::Other => ReasoningPlan {
            fields: Some(json!({"reasoning_effort": three(effort)})),
            temperature: true,
            max_tokens: Some(output),
        },
        Family::Gpt5 => ReasoningPlan {
            fields: Some(json!({"reasoning": {"effort": match effort {
                Effort::None => "none",
                e => three(e),
            }}})),
            temperature: false,
            max_tokens: Some(output),
        },
        Family::Gpt6 => ReasoningPlan {
            fields: Some(json!({"reasoning": {"effort": match effort {
                Effort::None => "none",
                Effort::Minimal | Effort::Low => "low",
                Effort::Medium => "medium",
                Effort::High => "high",
                Effort::XHigh => "xhigh",
                Effort::Max => "max",
            }}})),
            temperature: false,
            max_tokens: Some(output),
        },
        Family::Nova2 => {
            if effort == Effort::None {
                return ReasoningPlan {
                    fields: None,
                    temperature: true,
                    max_tokens: Some(output),
                };
            }
            let level = three(effort);
            ReasoningPlan {
                fields: Some(
                    json!({"reasoningConfig": {"type": "enabled", "maxReasoningEffort": level}}),
                ),
                // Nova rejects temperature, topP and maxTokens at high effort.
                temperature: level != "high",
                max_tokens: (level != "high").then_some(output),
            }
        }
        Family::ClaudeNoThinking => ReasoningPlan {
            fields: None,
            temperature: false,
            max_tokens: Some(output),
        },
    }
}

/// Beta flag required by Claude on Amazon Bedrock for `thinking.block_binding`.
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

/// How signed reasoning blocks and model-capability fallbacks are applied on
/// Converse retries, driven by server responses rather than model names.
#[derive(Debug, Clone, Copy, Default)]
struct ReplayPolicy {
    /// Omit replayed reasoning blocks from turns before the current user turn.
    strip_prior: bool,
    /// Omit all replayed reasoning blocks (fallback when `block_binding` is
    /// unavailable, thinking is disabled, or a signature is invalid).
    strip_all: bool,
    /// Ask Bedrock to drop thinking blocks that fail the conversation prefix
    /// check (`thinking.block_binding.prefix_mismatch_behavior = "drop_block"`
    /// with `anthropic_beta: ["thinking-binding-controls-2026-08-01"]`).
    drop_block: bool,
    /// Replace `thinking: {type: "disabled"}` with adaptive low effort after
    /// the model refuses disabling thinking.
    force_adaptive_low: bool,
    /// Step `output_config.effort` down from `xhigh`/`max` to `high` after the
    /// model refuses a higher effort level.
    cap_effort_high: bool,
}

/// Facts about a built Converse request needed to recover from 400 refusals
/// without depending on hardcoded model names.
#[derive(Debug, Clone, Copy)]
struct RequestMeta {
    /// Index in `body["messages"]` of the latest non-`toolResult` user turn.
    current_turn_start: usize,
    /// Whether `body["messages"]` still carries any replayed `reasoningContent`
    /// block before `current_turn_start`.
    remaining_prior_thinking: bool,
    /// Whether `body["messages"]` still carries any replayed `reasoningContent`
    /// block at all.
    remaining_any_thinking: bool,
    /// Whether `additionalModelRequestFields.thinking.type == "disabled"`.
    thinking_disabled: bool,
    /// Whether `additionalModelRequestFields.output_config.effort` is `xhigh`
    /// or `max`.
    effort_above_high: bool,
}

pub struct BedrockProvider {
    http: reqwest::Client,
    config: BedrockConfig,
    options: ProviderOptions,
    /// Cleared when Bedrock refuses cache points (or breakpoints) for this
    /// model.
    send_cache: AtomicBool,
    /// Cleared when Bedrock refuses a cache point's `ttl` for this model:
    /// the 5-minute cache then.
    send_ttl: AtomicBool,
    /// Cleared when the model refuses `temperature`.
    send_temperature: AtomicBool,
    /// Cleared when the Responses API is refused (GPT only): Converse then.
    send_responses: AtomicBool,
    /// Cleared when `ConverseStream` is refused (a key without
    /// `bedrock:InvokeModelWithResponseStream`): whole replies then.
    send_stream: AtomicBool,
    /// Cleared when a reasoning summary (`thinking.display`, or the Responses
    /// API's `reasoning.summary`) is refused.
    send_summary: AtomicBool,
    /// Cleared when `bedrock-mantle` refuses web search for this model.
    send_web: AtomicBool,
    /// Set for this turn after Bedrock refuses a prior turn's replayed thinking
    /// block because the conversation prefix changed: omit earlier turns'
    /// thinking so this turn keeps its own thinking and prompt cache intact.
    strip_prior_thinking: AtomicBool,
    /// Set for this turn after Bedrock refuses a replayed thinking block and
    /// accepts `prefix_mismatch_behavior = "drop_block"`.
    drop_stale_thinking: AtomicBool,
}

/// GPT models AWS offers web search to (the 5.4, 5.5 and 5.6 families,
/// 2026-08) — tried for later GPT too; a refusal is remembered.
pub fn searches_on_mantle(model_id: &str) -> bool {
    matches!(family(model_id), Family::Gpt5 | Family::Gpt6)
        && crate::responses::gpt_version(model_id).is_some_and(|v| v >= (5, 4))
}

/// A refusal of the streaming operation itself, answered by asking for the
/// whole reply instead.
fn stream_refused(f: &ProviderFailure) -> bool {
    matches!(
        f,
        ProviderFailure::Auth(403, _)
            | ProviderFailure::Rejected(404 | 405 | 415, _)
            | ProviderFailure::Server(501, _)
    )
}

/// A one-hour cache point is among these blocks (a system list, or messages).
fn asks_hour(blocks: &Value) -> bool {
    let point_in = |list: &Value| {
        list.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|b| b["cachePoint"]["ttl"].as_str() == Some("1h"))
        })
    };
    point_in(blocks)
        || blocks
            .as_array()
            .is_some_and(|ms| ms.iter().any(|m| point_in(&m["content"])))
}

/// Add a beta identifier to `fields["anthropic_beta"]` without duplicates.
fn add_anthropic_beta(fields: &mut Value, beta: &str) {
    match fields
        .get_mut("anthropic_beta")
        .and_then(Value::as_array_mut)
    {
        Some(list) => {
            if !list.iter().any(|v| v.as_str() == Some(beta)) {
                list.push(json!(beta));
            }
        }
        None => {
            fields["anthropic_beta"] = json!([beta]);
        }
    }
}

/// Whether a lowercased 400 detail reports a thinking block that failed
/// Claude's conversation prefix check.
fn is_thinking_binding_mismatch(d: &str) -> bool {
    d.contains("bound to a different conversation") || d.contains("prefix_mismatch_behavior")
}

/// Whether a lowercased 400 detail reports an invalid thinking-block signature.
fn is_thinking_signature_error(d: &str) -> bool {
    d.contains("signature") && d.contains("thinking")
}

/// Whether a lowercased 400 detail reports that the endpoint or model refused
/// `thinking.block_binding` or its beta flag.
fn is_block_binding_refused(d: &str) -> bool {
    d.contains("block_binding")
        || d.contains("thinking-binding-controls")
        || d.contains("anthropic_beta")
}

/// Whether a lowercased 400 detail says an assistant `tool_use` turn is missing
/// its leading thinking block.
fn is_missing_thinking_error(d: &str) -> bool {
    d.contains("expected") && d.contains("thinking") && d.contains("tool_use")
}

/// Whether a lowercased 400 detail says the model does not allow disabling
/// thinking (`thinking: {type: "disabled"}`).
fn is_thinking_disabled_refused(d: &str) -> bool {
    d.contains("thinking") && (d.contains("disabled") || d.contains("between_tools"))
}

/// Whether a lowercased 400 detail says the requested `output_config.effort`
/// level (`xhigh` / `max`) is not accepted by the model.
fn is_effort_level_refused(d: &str) -> bool {
    (d.contains("effort") || d.contains("output_config"))
        && (d.contains("xhigh")
            || d.contains("max")
            || d.contains("not supported")
            || d.contains("invalid")
            || d.contains("expected"))
}

/// The message index named first in a block validation error, e.g.
/// `messages.3.content.0: ...` -> `Some(3)`.
fn error_message_index(d: &str) -> Option<usize> {
    let rest = d.split("messages.").nth(1)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// The failure an event-stream exception frame stands for.
fn stream_exception(kind: &str, payload: &[u8]) -> ProviderFailure {
    let status = match kind {
        "throttlingException" => 429,
        "serviceUnavailableException" => 503,
        "internalServerException" | "modelStreamErrorException" => 500,
        "modelTimeoutException" => 408,
        "accessDeniedException" => 403,
        "resourceNotFoundException" => 404,
        "validationException" => 400,
        _ => 502,
    };
    ProviderFailure::from_http(status, &String::from_utf8_lossy(payload))
}

impl BedrockProvider {
    pub fn new(config: BedrockConfig) -> Self {
        let http = crate::openai::http_client(config.timeout);
        Self {
            http,
            config,
            options: ProviderOptions::default(),
            send_cache: AtomicBool::new(true),
            send_ttl: AtomicBool::new(true),
            send_temperature: AtomicBool::new(true),
            send_responses: AtomicBool::new(true),
            send_stream: AtomicBool::new(true),
            send_summary: AtomicBool::new(true),
            send_web: AtomicBool::new(true),
            strip_prior_thinking: AtomicBool::new(false),
            drop_stale_thinking: AtomicBool::new(false),
        }
    }

    pub fn with_options(mut self, options: ProviderOptions) -> Self {
        self.options = options;
        self
    }

    /// Converse request body: system blocks, strictly alternating turns that
    /// start with the user, and the model family's reasoning fields. With
    /// `cache`, a cache point ends the system blocks and, when the
    /// conversation is being sent again (it holds an assistant turn), the last
    /// two user turns: the older is where the previous call wrote its cache.
    pub fn converse_body(&self, messages: &[AgentMessage], cache: bool) -> Value {
        let temperature = self.send_temperature.load(Ordering::Relaxed);
        let plan = reasoning_plan(&self.config.model, self.options);
        self.converse_request(
            messages,
            cache,
            cache && self.hour_cache(),
            temperature,
            false,
            !self.effort_refused(),
            plan,
            None,
            ReplayPolicy::default(),
        )
        .0
    }

    /// Cache points ask for an hour: the model offers it, the setting wants
    /// it, and this connection was not refused it.
    fn hour_cache(&self) -> bool {
        self.options.cache_ttl == crate::CacheTtl::OneHour
            && crate::responses::offers_hour_cache(&self.config.model)
            && self.send_ttl.load(Ordering::Relaxed)
    }

    /// The most this model writes in one reply, when known.
    fn model_max(&self) -> Option<u32> {
        max_output(&self.config.model).or(self.options.model_max_output)
    }

    /// This model refused `reasoning_effort` in this process (a model Korestra
    /// knows no reasoning control for; `Family::Other`).
    fn effort_refused(&self) -> bool {
        crate::responses::refused(
            &format!("effort {}", self.config.runtime_base()),
            &self.config.model,
        )
    }

    /// This model refused `thinking: {type: "disabled"}` in this process.
    fn disable_thinking_refused(&self) -> bool {
        crate::responses::refused(
            &format!("no-disable {}", self.config.runtime_base()),
            &self.config.model,
        )
    }

    /// This model refused an `output_config.effort` above `high` in this process.
    fn cap_effort_refused(&self) -> bool {
        crate::responses::refused(
            &format!("cap-effort {}", self.config.runtime_base()),
            &self.config.model,
        )
    }

    /// `display`: a Claude that thinks adaptively is asked for a summary of
    /// its thinking — the newer ones return empty thinking otherwise.
    #[allow(clippy::too_many_arguments)]
    fn converse_request(
        &self,
        messages: &[AgentMessage],
        cache: bool,
        hour: bool,
        temperature: bool,
        display: bool,
        reasoning: bool,
        plan: ReasoningPlan,
        tools: Option<&[crate::ToolDef]>,
        policy: ReplayPolicy,
    ) -> (Value, RequestMeta) {
        use crate::tools::Wire;
        /// One Converse turn: blocks that must lead (tool results; signed
        /// reasoning), the text, files, then blocks that end it (tool uses).
        struct Turn<'a> {
            role: &'static str,
            lead: Vec<Value>,
            text: String,
            files: Vec<&'a crate::MediaPart>,
            tail: Vec<Value>,
        }
        let mut system = Vec::new();
        let mut turns: Vec<Turn> = Vec::new();
        let wired: Vec<Wire> = match tools {
            Some(_) => crate::tools::wire(messages),
            None => messages.iter().map(Wire::Message).collect(),
        };
        for w in wired {
            let next = match w {
                Wire::Message(m) if m.role == "system" => {
                    system.push(json!({"text": m.content}));
                    continue;
                }
                Wire::Message(m) => {
                    let role = if m.role == "assistant" {
                        "assistant"
                    } else {
                        "user"
                    };
                    Turn {
                        role,
                        lead: vec![],
                        text: m.content.clone(),
                        files: if role == "user" {
                            m.parts.iter().collect()
                        } else {
                            vec![]
                        },
                        tail: vec![],
                    }
                }
                // Claude that thinks must be given its signed thinking back
                // with its tool uses.
                Wire::Calls { calls, replay } => Turn {
                    role: "assistant",
                    lead: replay["bedrock"].as_array().cloned().unwrap_or_default(),
                    text: String::new(),
                    files: vec![],
                    tail: calls
                        .into_iter()
                        .map(|c| {
                            json!({"toolUse": {"toolUseId": c.id, "name": c.name, "input": c.args}})
                        })
                        .collect(),
                },
                Wire::Results { outputs, parts } => Turn {
                    role: "user",
                    lead: outputs
                        .into_iter()
                        .map(|(id, output)| {
                            let output = if output.trim().is_empty() {
                                "(empty)".to_string()
                            } else {
                                output
                            };
                            json!({"toolResult": {"toolUseId": id, "content": [{"text": output}]}})
                        })
                        .collect(),
                    text: String::new(),
                    files: parts.iter().collect(),
                    tail: vec![],
                },
            };
            match turns.last_mut() {
                Some(last) if last.role == next.role => {
                    last.lead.extend(next.lead);
                    if !next.text.is_empty() {
                        if !last.text.is_empty() {
                            last.text.push_str("\n\n");
                        }
                        last.text.push_str(&next.text);
                    }
                    last.files.extend(next.files);
                    last.tail.extend(next.tail);
                }
                _ => turns.push(next),
            }
        }
        if turns.first().is_some_and(|t| t.role == "assistant") {
            turns.insert(
                0,
                Turn {
                    role: "user",
                    lead: vec![],
                    text: "(conversation so far)".into(),
                    files: vec![],
                    tail: vec![],
                },
            );
        }
        let current_turn_start = turns
            .iter()
            .rposition(|t| {
                t.role == "user" && !t.lead.iter().any(|b| b.get("toolResult").is_some())
            })
            .unwrap_or(0);
        let is_reasoning = |b: &Value| b.get("reasoningContent").is_some();
        if policy.strip_all || policy.strip_prior {
            for (idx, t) in turns.iter_mut().enumerate() {
                if t.role == "assistant"
                    && (policy.strip_all || (policy.strip_prior && idx < current_turn_start))
                {
                    t.lead.retain(|b| !is_reasoning(b));
                }
            }
        }
        let remaining_prior_thinking = turns[..current_turn_start]
            .iter()
            .any(|t| t.role == "assistant" && t.lead.iter().any(is_reasoning));
        let remaining_any_thinking = remaining_prior_thinking
            || turns[current_turn_start..]
                .iter()
                .any(|t| t.role == "assistant" && t.lead.iter().any(is_reasoning));
        let mut messages: Vec<Value> = turns
            .into_iter()
            .map(|t| {
                let mut content = t.lead;
                // A turn of text alone keeps its text block, even empty.
                if !t.text.is_empty()
                    || (content.is_empty() && t.tail.is_empty() && t.files.is_empty())
                {
                    content.push(json!({"text": t.text}));
                }
                content.extend(t.files.into_iter().map(converse_block));
                content.extend(t.tail);
                json!({"role": t.role, "content": content})
            })
            .collect();
        if cache {
            // The one-hour lifetime where offered; no
            // `ttl` is the 5-minute cache.
            let point = || {
                if hour {
                    json!({"cachePoint": {"type": "default", "ttl": "1h"}})
                } else {
                    json!({"cachePoint": {"type": "default"}})
                }
            };
            if !system.is_empty() {
                system.push(point());
            }
            if messages.iter().any(|m| m["role"] == "assistant") {
                for m in messages
                    .iter_mut()
                    .rev()
                    .filter(|m| m["role"] == "user")
                    .take(2)
                {
                    if let Some(content) = m["content"].as_array_mut() {
                        content.push(point());
                    }
                }
            }
        }
        let mut body = json!({"messages": messages});
        if !system.is_empty() {
            body["system"] = Value::Array(system);
        }
        let mut fields = plan.fields.filter(|_| reasoning);
        if policy.force_adaptive_low
            && fields
                .as_ref()
                .is_some_and(|f| f["thinking"]["type"] == "disabled")
        {
            fields = Some(json!({
                "thinking": {"type": "adaptive"},
                "output_config": {"effort": "low"},
            }));
        }
        if policy.cap_effort_high {
            if let Some(f) = fields.as_mut() {
                if matches!(
                    f.pointer("/output_config/effort").and_then(Value::as_str),
                    Some("xhigh" | "max")
                ) {
                    f["output_config"]["effort"] = json!("high");
                }
            }
        }
        let thinking_disabled = fields
            .as_ref()
            .is_some_and(|f| f["thinking"]["type"] == "disabled");
        let effort_above_high = fields.as_ref().is_some_and(|f| {
            matches!(
                f.pointer("/output_config/effort").and_then(Value::as_str),
                Some("xhigh" | "max")
            )
        });
        if policy.drop_block && !thinking_disabled {
            let mut obj = fields.unwrap_or_else(|| json!({"thinking": {"type": "adaptive"}}));
            if !obj["thinking"].is_object() {
                obj["thinking"] = json!({"type": "adaptive"});
            }
            obj["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
            add_anthropic_beta(&mut obj, THINKING_BINDING_BETA);
            fields = Some(obj);
        }
        let mut inference = serde_json::Map::new();
        if let Some(max) = plan.max_tokens {
            let max = if policy.force_adaptive_low {
                max.max(16_000)
            } else {
                max
            };
            inference.insert("maxTokens".into(), json!(max));
        }
        if plan.temperature && temperature && !policy.force_adaptive_low {
            inference.insert("temperature".into(), json!(0.0));
        }
        if !inference.is_empty() {
            body["inferenceConfig"] = Value::Object(inference);
        }
        if let Some(mut fields) = fields {
            if display && fields["thinking"]["type"] == "adaptive" {
                fields["thinking"]["display"] = json!("summarized");
            }
            body["additionalModelRequestFields"] = fields;
        }
        if let Some(defs) = tools {
            body["toolConfig"] = json!({"tools": defs.iter().map(|d| json!({"toolSpec": {
                "name": crate::wire_name(&d.name),
                "description": d.description,
                "inputSchema": {"json": d.parameters},
            }})).collect::<Vec<_>>()});
        }
        (
            body,
            RequestMeta {
                current_turn_start,
                remaining_prior_thinking,
                remaining_any_thinking,
                thinking_disabled,
                effort_above_high,
            },
        )
    }

    async fn converse(
        &self,
        messages: Vec<AgentMessage>,
        sink: Option<&StreamSink>,
        room: Option<u32>,
        tools: Option<&[crate::ToolDef]>,
    ) -> Result<ProviderResponse, ProviderFailure> {
        let first_cache =
            explicit_cache(&self.config.model) && self.send_cache.load(Ordering::Relaxed);
        let first_hour = first_cache && self.hour_cache();
        let mut hour = first_hour;
        let first_temperature = self.send_temperature.load(Ordering::Relaxed);
        let first_stream = sink.is_some() && self.send_stream.load(Ordering::Relaxed);
        let first_display = sink.is_some() && self.send_summary.load(Ordering::Relaxed);
        let first_reasoning = !self.effort_refused();
        let first_strip_prior = self.strip_prior_thinking.load(Ordering::Relaxed);
        let first_drop_block = self.drop_stale_thinking.load(Ordering::Relaxed);
        let first_adaptive_low = self.disable_thinking_refused();
        let first_cap_effort = self.cap_effort_refused();
        let (mut cache, mut temperature, mut stream, mut display, mut reasoning) = (
            first_cache,
            first_temperature,
            first_stream,
            first_display,
            first_reasoning,
        );
        let mut policy = ReplayPolicy {
            strip_prior: first_strip_prior,
            strip_all: false,
            drop_block: first_drop_block,
            force_adaptive_low: first_adaptive_low,
            cap_effort_high: first_cap_effort,
        };
        let mut tried_strip_prior = first_strip_prior;
        let mut tried_drop_block = first_drop_block;
        let mut tried_strip_all = false;
        // Only a guessed control is dropped: a model Korestra knows no reasoning
        // fields for, asked with `reasoning_effort` like gpt-oss.
        let guessed = family(&self.config.model) == Family::Other && self.options.effort.is_some();
        loop {
            // A streamed reply may take the model's whole allowance.
            let plan = if sink.is_some() && stream {
                streamed_plan(&self.config.model, self.options, room)
            } else {
                reasoning_plan(&self.config.model, self.options)
            };
            let (body, meta) = self.converse_request(
                &messages,
                cache,
                cache && hour,
                temperature,
                display,
                reasoning,
                plan,
                tools,
                policy,
            );
            // Writes are one-hour only when a one-hour point was placed.
            let long = asks_hour(&body["system"]) || asks_hour(&body["messages"]);
            let result = match sink {
                Some(sink) if stream => self.post_stream(&body, sink, long).await,
                Some(sink) => self.post(&body, long).await.map(|(reply, reasoning)| {
                    if !reasoning.trim().is_empty() {
                        sink(StreamEvent::Reasoning(reasoning));
                    }
                    sink(StreamEvent::Text(reply.text.clone()));
                    reply
                }),
                None => self.post(&body, long).await.map(|(reply, _)| reply),
            };
            match result {
                // A model or Region that refuses cache points, `temperature`,
                // a thinking summary, thinking/effort settings, or a replayed
                // thinking block whose conversation prefix changed: recover and
                // ask again regardless of model name.
                Err(ProviderFailure::Rejected(400, detail)) => {
                    let d = detail.to_ascii_lowercase();
                    if is_thinking_binding_mismatch(&d) {
                        let in_prior_turn =
                            error_message_index(&d).is_none_or(|idx| idx < meta.current_turn_start);
                        if !tried_strip_prior && meta.remaining_prior_thinking && in_prior_turn {
                            tried_strip_prior = true;
                            policy.strip_prior = true;
                        } else if !tried_drop_block && !meta.thinking_disabled {
                            tried_drop_block = true;
                            policy.drop_block = true;
                        } else if !tried_strip_all && meta.remaining_any_thinking {
                            tried_strip_all = true;
                            policy.strip_all = true;
                            policy.drop_block = false;
                        } else {
                            return Err(ProviderFailure::Rejected(400, detail));
                        }
                    } else if policy.drop_block && is_block_binding_refused(&d) {
                        policy.drop_block = false;
                        if !tried_strip_all && meta.remaining_any_thinking {
                            tried_strip_all = true;
                            policy.strip_all = true;
                        }
                    } else if policy.strip_prior && is_missing_thinking_error(&d) {
                        policy.strip_prior = false;
                        if !tried_drop_block && !meta.thinking_disabled {
                            tried_drop_block = true;
                            policy.drop_block = true;
                        } else {
                            return Err(ProviderFailure::Rejected(400, detail));
                        }
                    } else if !tried_strip_all
                        && meta.remaining_any_thinking
                        && is_thinking_signature_error(&d)
                    {
                        tried_strip_all = true;
                        policy.strip_all = true;
                        policy.drop_block = false;
                    } else if meta.thinking_disabled
                        && !policy.force_adaptive_low
                        && is_thinking_disabled_refused(&d)
                    {
                        policy.force_adaptive_low = true;
                    } else if meta.effort_above_high
                        && !policy.cap_effort_high
                        && is_effort_level_refused(&d)
                    {
                        policy.cap_effort_high = true;
                    // A refused lifetime first: the cache itself may stay.
                    } else if cache && hour && d.contains("ttl") {
                        hour = false;
                    } else if cache && d.contains("cache") {
                        cache = false;
                    } else if temperature && d.contains("temperature") {
                        temperature = false;
                    } else if display && d.contains("display") {
                        display = false;
                    } else if reasoning
                        && guessed
                        && (d.contains("reasoning_effort")
                            || d.contains("additionalmodelrequestfields")
                            || d.contains("extraneous key"))
                    {
                        reasoning = false;
                    } else if tools.is_some() && crate::tools::names_tools(&detail) {
                        // Native tools refused: remembered, and the gateway
                        // asks with them as text.
                        crate::tools::remember_refusal(
                            &self.config.runtime_base(),
                            &self.config.model,
                            &detail,
                        );
                        return Err(crate::tools::refusal(&detail));
                    } else {
                        return Err(ProviderFailure::Rejected(400, detail));
                    }
                }
                Err(refused) if stream && stream_refused(&refused) => {
                    tracing::warn!(
                        model = %self.config.model,
                        "Bedrock refused ConverseStream ({refused}); chat replies arrive whole"
                    );
                    stream = false;
                }
                Ok(reply) => {
                    for (was, now, flag) in [
                        (first_cache, cache, &self.send_cache),
                        (first_hour, hour, &self.send_ttl),
                        (first_temperature, temperature, &self.send_temperature),
                        (first_stream, stream, &self.send_stream),
                        (first_display, display, &self.send_summary),
                    ] {
                        if was && !now {
                            flag.store(false, Ordering::Relaxed);
                        }
                    }
                    if policy.strip_prior != first_strip_prior {
                        self.strip_prior_thinking
                            .store(policy.strip_prior, Ordering::Relaxed);
                        if policy.strip_prior {
                            tracing::warn!(
                                model = %self.config.model,
                                "Bedrock rejected a thinking block from an earlier turn because \
                                 the conversation prefix changed; omitting prior turns' thinking \
                                 for this turn"
                            );
                        }
                    }
                    if policy.drop_block != first_drop_block {
                        self.drop_stale_thinking
                            .store(policy.drop_block, Ordering::Relaxed);
                        if policy.drop_block {
                            tracing::warn!(
                                model = %self.config.model,
                                "Bedrock rejected a replayed thinking block because the \
                                 conversation prefix changed; retrying with \
                                 prefix_mismatch_behavior=drop_block"
                            );
                        }
                    }
                    if !first_adaptive_low && policy.force_adaptive_low {
                        crate::responses::remember_refusal(
                            &format!("no-disable {}", self.config.runtime_base()),
                            &self.config.model,
                        );
                        tracing::warn!(
                            model = %self.config.model,
                            "Bedrock refused thinking:disabled for this model; using adaptive low effort"
                        );
                    }
                    if !first_cap_effort && policy.cap_effort_high {
                        crate::responses::remember_refusal(
                            &format!("cap-effort {}", self.config.runtime_base()),
                            &self.config.model,
                        );
                        tracing::warn!(
                            model = %self.config.model,
                            "Bedrock refused effort above high for this model; capping at high"
                        );
                    }
                    if first_reasoning && !reasoning {
                        crate::responses::remember_refusal(
                            &format!("effort {}", self.config.runtime_base()),
                            &self.config.model,
                        );
                        tracing::warn!(
                            model = %self.config.model,
                            "Bedrock refused reasoning_effort for this model; it answers at its own depth"
                        );
                    }
                    return Ok(reply);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// One `ConverseStream` call: text and reasoning deltas to `sink` as
    /// their frames arrive; the usage from the closing `metadata` event.
    async fn post_stream(
        &self,
        body: &Value,
        sink: &StreamSink,
        long: bool,
    ) -> Result<ProviderResponse, ProviderFailure> {
        let url = format!(
            "{}/model/{}/converse-stream",
            self.config.runtime_base(),
            encode_segment(&self.config.model)
        );
        let started = std::time::Instant::now();
        let mut response = self.send(&url, body).await?;
        let mut decoder = crate::eventstream::Decoder::default();
        let mut text = String::new();
        let mut usage: Option<Value> = None;
        let mut stop: Option<String> = None;
        // Native tool uses and reasoning, by content block.
        let mut blocks: std::collections::BTreeMap<u64, StreamBlock> = Default::default();
        while let Some(chunk) = response.chunk().await.map_err(transport_failure)? {
            decoder.push(&chunk);
            while let Some(frame) = decoder
                .next_frame()
                .map_err(ProviderFailure::Disconnected)?
            {
                if matches!(frame.header(":message-type"), Some("exception" | "error")) {
                    let kind = frame
                        .header(":exception-type")
                        .or(frame.header(":error-code"))
                        .unwrap_or("");
                    return Err(stream_exception(kind, &frame.payload));
                }
                let payload: Value = serde_json::from_slice(&frame.payload).unwrap_or(Value::Null);
                let index = payload["contentBlockIndex"].as_u64().unwrap_or(0);
                match frame.header(":event-type") {
                    Some("contentBlockStart") => {
                        let start = &payload["start"]["toolUse"];
                        if let Some(name) = start["name"].as_str() {
                            blocks.entry(index).or_default().tool = Some(name.to_string());
                        }
                    }
                    Some("contentBlockDelta") => {
                        let delta = &payload["delta"];
                        if let Some(t) = delta["text"].as_str().filter(|t| !t.is_empty()) {
                            text.push_str(t);
                            sink(StreamEvent::Text(t.to_string()));
                        }
                        let thought = &delta["reasoningContent"];
                        if let Some(r) = thought["text"].as_str().filter(|r| !r.is_empty()) {
                            sink(StreamEvent::Reasoning(r.to_string()));
                            blocks.entry(index).or_default().thinking.push_str(r);
                        }
                        if let Some(sig) = thought["signature"].as_str() {
                            blocks.entry(index).or_default().signature.push_str(sig);
                        }
                        if let Some(r) = thought["redactedContent"].as_str() {
                            blocks.entry(index).or_default().redacted.push_str(r);
                        }
                        if let Some(input) = delta["toolUse"]["input"].as_str() {
                            blocks.entry(index).or_default().input.push_str(input);
                        }
                    }
                    Some("messageStop") => {
                        stop = Some(payload["stopReason"].as_str().unwrap_or("").to_string());
                    }
                    Some("metadata") => usage = Some(payload["usage"].clone()),
                    _ => {}
                }
            }
        }
        let counted = usage
            .as_ref()
            .map(|u| crate::TokenUsage::from_bedrock_asked(u, long))
            .unwrap_or_default();
        let raw_calls: Vec<(String, String)> = blocks
            .values()
            .filter_map(|b| Some((b.tool.clone()?, b.input.clone())))
            .collect();
        if !raw_calls.is_empty() && matches!(stop.as_deref(), Some("max_tokens" | "length")) {
            return Err(self.allowance(
                ProviderFailure::OutputLimit {
                    allowed: None,
                    model_max: None,
                    usage: counted,
                },
                body,
            ));
        }
        let mut calls: Vec<(String, Value)> = Vec::with_capacity(raw_calls.len());
        for (name, input) in raw_calls {
            let Ok(val) = crate::tools::parse_args_strict(&json!(input)) else {
                return Err(self.allowance(
                    ProviderFailure::OutputLimit {
                        allowed: None,
                        model_max: None,
                        usage: counted,
                    },
                    body,
                ));
            };
            calls.push((name, val));
        }
        // Bedrock always ends a reply with `messageStop`: without it the
        // stream was cut, whatever text arrived.
        if let Some(failure) = crate::unfinished(
            stop.as_deref(),
            !text.trim().is_empty() || !calls.is_empty(),
            true,
            counted,
            started,
        ) {
            return Err(self.allowance(failure, body));
        }
        if !calls.is_empty() {
            let signed: Vec<Value> = blocks.values().filter_map(StreamBlock::signed).collect();
            text = crate::tools::calls_text(&calls, replay(signed));
        }
        // Bedrock's `totalTokens` omits cache read/write input tokens; include
        // them via `counted` so budget accounting reflects real token spend.
        let counted_total = counted.input.saturating_add(counted.output);
        let total_tokens = (counted_total > 0)
            .then_some(counted_total)
            .or_else(|| usage.as_ref().and_then(|u| u["totalTokens"].as_u64()));
        Ok(ProviderResponse {
            text,
            cost_micros: total_tokens.unwrap_or(0).saturating_mul(100),
            total_tokens,
            usage: counted,
        })
    }

    /// An output-limit failure, with the allowance `body` asked for and the
    /// model's maximum.
    fn allowance(&self, failure: ProviderFailure, body: &Value) -> ProviderFailure {
        let asked = body["inferenceConfig"]["maxTokens"]
            .as_u64()
            .or_else(|| body["max_output_tokens"].as_u64())
            .and_then(|n| u32::try_from(n).ok());
        failure.with_allowance(asked, self.model_max())
    }

    /// POST and hand back the response once its status is a success.
    async fn send(&self, url: &str, body: &Value) -> Result<reqwest::Response, ProviderFailure> {
        let response = self
            .http
            .post(url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .header("Content-Type", "application/json")
            .json(body)
            .send()
            .await
            .map_err(transport_failure)?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderFailure::from_http(status.as_u16(), &text));
        }
        Ok(response)
    }

    /// GPT-5 onward through the Responses API on `bedrock-runtime`, the only
    /// API through which Bedrock caches them; nothing is stored.
    async fn respond(
        &self,
        messages: &[AgentMessage],
        sink: Option<&StreamSink>,
        room: Option<u32>,
        functions: Option<&[crate::ToolDef]>,
    ) -> Result<ProviderResponse, ProviderFailure> {
        let url = format!("{}/openai/v1/responses", self.config.runtime_base());
        self.respond_at(
            &url,
            &self.config.model,
            messages,
            sink,
            None,
            room,
            functions,
        )
        .await
    }

    /// The Responses API at `url` for `model`, with `tools` when given.
    #[allow(clippy::too_many_arguments)]
    async fn respond_at(
        &self,
        url: &str,
        model: &str,
        messages: &[AgentMessage],
        sink: Option<&StreamSink>,
        tools: Option<Value>,
        room: Option<u32>,
        functions: Option<&[crate::ToolDef]>,
    ) -> Result<ProviderResponse, ProviderFailure> {
        let plan = match sink {
            Some(_) => streamed_plan(&self.config.model, self.options, room),
            None => reasoning_plan(&self.config.model, self.options),
        };
        let first_cache = crate::responses::explicit_breakpoints(&self.config.model)
            && self.send_cache.load(Ordering::Relaxed);
        let first_summary = sink.is_some() && self.send_summary.load(Ordering::Relaxed);
        let (mut cache, mut summary) = (first_cache, first_summary);
        loop {
            let reasoning = plan
                .fields
                .as_ref()
                .and_then(|f| f.get("reasoning"))
                .cloned();
            let ask = crate::responses::Ask {
                // GPT counts its reasoning inside `max_output_tokens`: leave
                // it room, or a high effort ends the reply before any text.
                max_output_tokens: plan.max_tokens.map(|m| {
                    if reasoning.is_some() {
                        m.max(32_000)
                    } else {
                        m
                    }
                }),
                reasoning,
                breakpoints: cache,
                cache_key: None,
                stream: sink.is_some(),
                summary,
                tools: tools.clone(),
                functions: functions.map(|f| f.to_vec()),
            };
            let body = crate::responses::body(model, messages, &ask);
            let asked = ask.max_output_tokens;
            let result = match sink {
                Some(sink) => match self.send(url, &body).await {
                    Ok(response) => {
                        let mut stream = crate::responses::Stream::default();
                        match crate::responses::read_sse(response, |v| stream.event(v, sink)).await
                        {
                            Ok(Some(plain)) => crate::responses::reply(&plain).inspect(|reply| {
                                crate::responses::replay_whole(&plain, sink);
                                sink(StreamEvent::Text(reply.text.clone()));
                            }),
                            Ok(None) => stream.finish(sink),
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(e),
                },
                None => match self.post_json(url, &body).await {
                    Ok(text) => crate::responses::reply(&text),
                    Err(e) => Err(e),
                },
            }
            .map_err(|f| f.with_allowance(asked, self.model_max()));
            match result {
                Err(ProviderFailure::Rejected(400, detail))
                    if cache && detail.to_ascii_lowercase().contains("cache") =>
                {
                    cache = false;
                }
                Err(ProviderFailure::Rejected(400, detail))
                    if summary && detail.to_ascii_lowercase().contains("summar") =>
                {
                    summary = false;
                }
                Err(ProviderFailure::Rejected(400, detail))
                    if functions.is_some() && crate::tools::names_tools(&detail) =>
                {
                    crate::tools::remember_refusal(
                        &self.config.runtime_base(),
                        &self.config.model,
                        &detail,
                    );
                    return Err(crate::tools::refusal(&detail));
                }
                Ok(reply) => {
                    if first_cache && !cache {
                        self.send_cache.store(false, Ordering::Relaxed);
                    }
                    if first_summary && !summary {
                        self.send_summary.store(false, Ordering::Relaxed);
                    }
                    return Ok(reply);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// A GPT model searching the web: the Responses API on `bedrock-mantle`
    /// with AWS's `web_search` tool — Bedrock's index and cache only unless
    /// the owner allowed the open web — the only place AWS offers it.
    /// `None`
    /// when mantle refused (remembered): the caller answers without it.
    async fn search_on_mantle(
        &self,
        messages: &[AgentMessage],
        sink: Option<&StreamSink>,
        room: Option<u32>,
        functions: Option<&[crate::ToolDef]>,
    ) -> Option<Result<ProviderResponse, ProviderFailure>> {
        let search = self.options.web_search?;
        let mantle = self.config.mantle_base();
        let model = &self.config.model;
        if !searches_on_mantle(model)
            || !self.send_web.load(Ordering::Relaxed)
            || crate::responses::web_refused(&mantle, model)
        {
            return None;
        }
        let url = format!("{mantle}/openai/v1/responses");
        let tools = json!([{
            "type": crate::responses::WEB_SEARCH_TOOL,
            "external_web_access": search.external_web_access,
        }]);
        // Mantle names models without a geography (`openai.gpt-5.6-terra`).
        let id = base_model_id(model);
        match self
            .respond_at(&url, &id, messages, sink, Some(tools), room, functions)
            .await
        {
            Err(refused) if crate::tools::is_refusal(&refused) => Some(Err(refused)),
            Err(refused)
                if crate::responses::unavailable(&refused)
                    || matches!(refused, ProviderFailure::Rejected(..)) =>
            {
                self.send_web.store(false, Ordering::Relaxed);
                crate::responses::remember_web_refusal(&mantle, model);
                tracing::warn!(
                    model = %model,
                    "Bedrock's web search (bedrock-mantle) refused this model or key \
                     ({refused}); answering without it"
                );
                None
            }
            other => Some(other),
        }
    }

    async fn answer(
        &self,
        messages: Vec<AgentMessage>,
        sink: Option<&StreamSink>,
        call: crate::CallOptions,
    ) -> Result<ProviderResponse, ProviderFailure> {
        let room = call.output_room;
        let tools = call.tools.as_deref().map(|t| t.as_slice());
        if call.web_search {
            if let Some(reply) = self.search_on_mantle(&messages, sink, room, tools).await {
                return reply;
            }
        }
        let (base, model) = (self.config.runtime_base(), &self.config.model);
        if !matches!(family(model), Family::Gpt5 | Family::Gpt6)
            || !self.send_responses.load(Ordering::Relaxed)
            || crate::responses::refused(&base, model)
        {
            return self.converse(messages, sink, room, tools).await;
        }
        match self.respond(&messages, sink, room, tools).await {
            Err(refused)
                if crate::responses::unavailable(&refused)
                    && !crate::tools::is_refusal(&refused) =>
            {
                let reply = self.converse(messages, sink, room, tools).await?;
                self.send_responses.store(false, Ordering::Relaxed);
                crate::responses::remember_refusal(&base, model);
                tracing::warn!(
                    model = %self.config.model,
                    "Bedrock refused the Responses API ({refused}); answering through Converse, \
                     which does not cache OpenAI models"
                );
                Ok(reply)
            }
            other => other,
        }
    }

    /// One POST; the reply body on success.
    async fn post_json(&self, url: &str, body: &Value) -> Result<String, ProviderFailure> {
        let response = self
            .http
            .post(url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .header("Content-Type", "application/json")
            .json(body)
            .send()
            .await
            .map_err(transport_failure)?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(ProviderFailure::from_http(status.as_u16(), &text));
        }
        Ok(text)
    }

    /// One Converse call: the reply, and the text of its reasoning blocks.
    async fn post(
        &self,
        body: &Value,
        long: bool,
    ) -> Result<(ProviderResponse, String), ProviderFailure> {
        let url = format!(
            "{}/model/{}/converse",
            self.config.runtime_base(),
            encode_segment(&self.config.model)
        );
        let text = self.post_json(&url, body).await?;
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| ProviderFailure::Disconnected(format!("unreadable reply: {e}")))?;
        let content: String = parsed
            .pointer("/output/message/content")
            .and_then(|c| c.as_array())
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default();
        let usage = parsed
            .get("usage")
            .map(|u| crate::TokenUsage::from_bedrock_asked(u, long))
            .unwrap_or_default();
        // Native tool uses are the reply, with the signed reasoning before
        // them to give back.
        let blocks: Vec<Value> = parsed
            .pointer("/output/message/content")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();
        let stop = parsed["stopReason"].as_str().unwrap_or("end_turn");
        let raw_calls: Vec<(String, Value)> = blocks
            .iter()
            .filter_map(|b| {
                let used = b.get("toolUse")?;
                let name = used["name"].as_str()?;
                Some((name.to_string(), used["input"].clone()))
            })
            .collect();
        if !raw_calls.is_empty() && matches!(stop, "max_tokens" | "length") {
            return Err(self.allowance(
                ProviderFailure::OutputLimit {
                    allowed: None,
                    model_max: None,
                    usage,
                },
                body,
            ));
        }
        let mut calls: Vec<(String, Value)> = Vec::with_capacity(raw_calls.len());
        for (name, input) in raw_calls {
            let Ok(val) = crate::tools::parse_args_strict(&input) else {
                return Err(self.allowance(
                    ProviderFailure::OutputLimit {
                        allowed: None,
                        model_max: None,
                        usage,
                    },
                    body,
                ));
            };
            calls.push((name, val));
        }
        let content = if calls.is_empty() {
            content
        } else {
            let signed: Vec<Value> = blocks
                .iter()
                .filter(|b| {
                    let r = &b["reasoningContent"];
                    r["redactedContent"].is_string()
                        || r["reasoningText"]["signature"]
                            .as_str()
                            .is_some_and(|s| !s.is_empty())
                })
                .cloned()
                .collect();
            crate::tools::calls_text(&calls, replay(signed))
        };
        if content.trim().is_empty() {
            let failure =
                crate::unfinished(Some(stop), false, false, usage, std::time::Instant::now())
                    .unwrap_or(ProviderFailure::Empty);
            return Err(self.allowance(failure, body));
        }
        let reasoning: String = parsed
            .pointer("/output/message/content")
            .and_then(|c| c.as_array())
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|b| b.pointer("/reasoningContent/reasoningText/text"))
                    .filter_map(|t| t.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default();
        let counted_total = usage.input.saturating_add(usage.output);
        let total_tokens = (counted_total > 0).then_some(counted_total).or_else(|| {
            parsed
                .pointer("/usage/totalTokens")
                .and_then(|t| t.as_u64())
        });
        Ok((
            ProviderResponse {
                text: content,
                cost_micros: total_tokens.unwrap_or(0).saturating_mul(100),
                total_tokens,
                usage,
            },
            reasoning,
        ))
    }
}

#[async_trait]
impl Provider for BedrockProvider {
    fn model_id(&self) -> String {
        self.config.model.clone()
    }

    async fn complete(&self, prompt_text: String) -> Result<ProviderResponse, ProviderFailure> {
        self.answer(
            vec![AgentMessage {
                parts: Vec::new(),
                role: "user".into(),
                content: prompt_text,
            }],
            None,
            crate::CallOptions::default(),
        )
        .await
    }

    async fn complete_messages(
        &self,
        messages: Vec<AgentMessage>,
    ) -> Result<ProviderResponse, ProviderFailure> {
        self.answer(messages, None, crate::CallOptions::default())
            .await
    }

    async fn complete_messages_streaming(
        &self,
        messages: Vec<AgentMessage>,
        sink: StreamSink,
    ) -> Result<ProviderResponse, ProviderFailure> {
        self.answer(messages, Some(&sink), crate::CallOptions::default())
            .await
    }

    async fn complete_messages_with(
        &self,
        messages: Vec<AgentMessage>,
        sink: Option<StreamSink>,
        call: crate::CallOptions,
    ) -> Result<ProviderResponse, ProviderFailure> {
        self.answer(messages, sink.as_ref(), call).await
    }

    fn native_tools(&self) -> bool {
        !crate::tools::refused(&self.config.runtime_base(), &self.config.model)
    }
}

/// One streamed content block: a tool use being written, or reasoning.
#[derive(Default)]
struct StreamBlock {
    tool: Option<String>,
    input: String,
    thinking: String,
    signature: String,
    redacted: String,
}

impl StreamBlock {
    /// The reasoning block to give back, when it is signed or redacted.
    fn signed(&self) -> Option<Value> {
        if !self.redacted.is_empty() {
            return Some(json!({"reasoningContent": {"redactedContent": self.redacted}}));
        }
        (!self.signature.is_empty()).then(|| {
            json!({"reasoningContent": {"reasoningText": {
                "text": self.thinking, "signature": self.signature,
            }}})
        })
    }
}

/// What a call must carry back on Bedrock: Claude's signed reasoning.
fn replay(signed: Vec<Value>) -> Value {
    if signed.is_empty() {
        Value::Null
    } else {
        json!({"bedrock": signed})
    }
}

/// A file as a Converse content block: `image`, `video` or `document` (bytes
/// as base64 in the JSON API). Converse takes no audio; a format it does not
/// list is said instead.
fn converse_block(p: &crate::MediaPart) -> Value {
    let Some(format) = p.bedrock_format() else {
        return json!({"text": p.not_sent("Bedrock takes no file of this kind")});
    };
    let source = json!({"bytes": p.data});
    match p.kind {
        crate::MediaKind::Image => json!({"image": {"format": format, "source": source}}),
        crate::MediaKind::Video => json!({"video": {"format": format, "source": source}}),
        crate::MediaKind::Pdf => json!({"document": {"format": format,
            "name": document_name(&p.name), "source": source}}),
        crate::MediaKind::Audio => json!({"text": p.not_sent("Bedrock takes no audio")}),
    }
}

/// Converse document names: letters, digits, single spaces, hyphens,
/// parentheses and square brackets; no extension.
fn document_name(name: &str) -> String {
    let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
    let mut out = String::new();
    for c in stem.chars() {
        let c = if c.is_ascii_alphanumeric() || "-()[]".contains(c) {
            c
        } else {
            ' '
        };
        if !(c == ' ' && out.ends_with(' ')) {
            out.push(c);
        }
    }
    let out = out.trim().to_string();
    if out.is_empty() {
        "document".into()
    } else {
        out.chars().take(100).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_recognized_through_prefixes_and_arns() {
        assert_eq!(
            base_model_id("us.anthropic.claude-opus-5"),
            "anthropic.claude-opus-5"
        );
        assert_eq!(
            base_model_id(
                "arn:aws:bedrock:us-east-1::foundation-model/anthropic.claude-sonnet-4-6"
            ),
            "anthropic.claude-sonnet-4-6"
        );
        assert!(matches!(
            family("global.anthropic.claude-sonnet-4-6"),
            Family::ClaudeAdaptive {
                max: true,
                xhigh: false,
                ..
            }
        ));
        assert_eq!(
            family("anthropic.claude-haiku-4-5-20251001-v1:0"),
            Family::ClaudeBudget
        );
        assert_eq!(
            family("anthropic.claude-3-5-haiku-20241022-v1:0"),
            Family::ClaudeNoThinking
        );
        assert_eq!(family("meta.llama3-70b-instruct-v1:0"), Family::Other);
        assert_eq!(encode_segment("a.b:0/c"), "a.b%3A0%2Fc");
    }
}
