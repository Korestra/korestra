// SPDX-License-Identifier: Apache-2.0
//! Where a setting comes from.
//!
//! Everything that can be set in the app is kept in the database and read
//! only from there: the connector logins, the model, the agent and chat
//! settings — a project's (its Settings page), an organization's, a person's.
//! Only the machine's variables (the database, the data directory, keys,
//! ports, the public URL, the readers it runs) come from the environment.
//!
//! [`var`] is the one read. A request, chat turn or agent run about a project
//! runs inside a [`ProjectScope`] (a task-local, carried into background tasks
//! by [`spawn`]), and the scope's [`SettingsSource`] answers. Outside any
//! project the source the installed [`SettingsLayers`] name for the process
//! answers ([`install`]): nothing a project or a person sets — "no model
//! configured", never a key from the environment.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use korestra_domain::authz::Action;
use korestra_domain::ProjectId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::caller::{ApiError, Caller, CallerPrincipal};
use crate::AppState;

// ---------------------------------------------------------------------------
// The catalog
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The machine's: always the environment.
    Platform,
    /// A project's: its project admin sets it in shared mode.
    Project,
    /// Kept for one person: only that person's chat turns read it.
    User,
    /// An organization's (shared mode): its owners and admins set it on the
    /// Organization page.
    Organization,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Platform => "platform",
            Scope::Project => "project",
            Scope::User => "user",
            Scope::Organization => "organization",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    /// A web address the server will call.
    Url,
    Number {
        min: i64,
        max: i64,
    },
    Choice(&'static [&'static str]),
    /// `on` / `off`.
    Switch,
}

#[derive(Debug, Clone, Copy)]
pub struct SettingDef {
    pub name: &'static str,
    pub scope: Scope,
    pub secret: bool,
    pub kind: Kind,
    /// The section of the settings screen.
    pub group: &'static str,
    pub label: &'static str,
    pub help: &'static str,
}

pub const fn project(
    name: &'static str,
    kind: Kind,
    group: &'static str,
    label: &'static str,
    help: &'static str,
) -> SettingDef {
    SettingDef {
        name,
        scope: Scope::Project,
        secret: false,
        kind,
        group,
        label,
        help,
    }
}

pub const fn project_secret(
    name: &'static str,
    group: &'static str,
    label: &'static str,
    help: &'static str,
) -> SettingDef {
    SettingDef {
        name,
        scope: Scope::Project,
        secret: true,
        kind: Kind::Text,
        group,
        label,
        help,
    }
}

/// A setting kept for one person (without sign-in, the owner's).
pub const fn mine(
    name: &'static str,
    kind: Kind,
    secret: bool,
    label: &'static str,
    help: &'static str,
) -> SettingDef {
    SettingDef {
        name,
        scope: Scope::User,
        secret,
        kind,
        group: GROUP_MY_MODEL,
        label,
        help,
    }
}

pub const fn platform(name: &'static str) -> SettingDef {
    SettingDef {
        name,
        scope: Scope::Platform,
        secret: false,
        kind: Kind::Text,
        group: "Platform",
        label: name,
        help: "",
    }
}

pub(crate) const PROVIDERS: &[&str] = &["openai", "bedrock"];

const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Prompt-cache lifetimes.
const CACHE_TTLS: &[&str] = &["1h", "5m"];

pub const GROUP_SOURCES: &str = "Connector logins";
/// A project's connectors: which it uses, and the project's own logins.
pub const GROUP_CONNECTORS: &str = "Connectors";
pub const GROUP_MODEL: &str = "Model";
pub const GROUP_PRICES: &str = "Model prices";
pub const GROUP_RAG: &str = "Search and RAG";
pub const GROUP_AGENT: &str = "Agent and chat";
pub const GROUP_MY_MODEL: &str = "Your model";

/// The names a model's endpoint is made of. They come WHOLE from one place —
/// a person's, the project's, or the organization's.
pub const MODEL_LAYER: &[&str] = &[
    "LLM_PROVIDER",
    "LLM_CHAT_PROVIDER",
    "LLM_BASE_URL",
    "LLM_API_KEY",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_REGION",
    "BEDROCK_REGION",
    "AWS_DEFAULT_REGION",
    "BEDROCK_ENDPOINT",
    "BEDROCK_CONTROL_ENDPOINT",
    "BEDROCK_MANTLE_ENDPOINT",
    "LLM_MODEL",
    "LLM_CHAT_MODEL",
    "LLM_CHAT_MODELS",
    "LLM_CONTEXT_TOKENS",
    "LLM_CHAT_CONTEXT_TOKENS",
    "LLM_PRICE_INPUT_PER_MTOK",
    "LLM_PRICE_OUTPUT_PER_MTOK",
    "LLM_PRICE_CACHE_READ_PER_MTOK",
    "LLM_PRICE_CACHE_WRITE_PER_MTOK",
    "LLM_PRICE_CACHE_WRITE_1H_PER_MTOK",
    "LLM_CHAT_PRICE_INPUT_PER_MTOK",
    "LLM_CHAT_PRICE_OUTPUT_PER_MTOK",
    "LLM_CHAT_PRICE_CACHE_READ_PER_MTOK",
    "LLM_CHAT_PRICE_CACHE_WRITE_PER_MTOK",
    "LLM_CHAT_PRICE_CACHE_WRITE_1H_PER_MTOK",
];

/// The part of [`MODEL_LAYER`] that says WHERE and WITH WHAT KEY; the rest
/// (model ids, windows, prices) a project may set over an inherited endpoint.
const ENDPOINT_NAMES: &[&str] = &[
    "LLM_PROVIDER",
    "LLM_CHAT_PROVIDER",
    "LLM_BASE_URL",
    "LLM_API_KEY",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_REGION",
    "BEDROCK_REGION",
    "AWS_DEFAULT_REGION",
    "BEDROCK_ENDPOINT",
    "BEDROCK_CONTROL_ENDPOINT",
    "BEDROCK_MANTLE_ENDPOINT",
];

/// Values that hold a model's endpoint: a key.
fn defines_endpoint(values: &HashMap<String, String>) -> bool {
    ["LLM_API_KEY", "AWS_BEARER_TOKEN_BEDROCK"]
        .iter()
        .any(|k| values.get(*k).is_some_and(|v| !v.trim().is_empty()))
}

/// The organization switch: may projects (and their members) use the
/// organization's model?
pub const ORG_MODEL_INHERIT: &str = "KORESTRA_ORG_MODEL_INHERIT";

/// Every variable Korestra reads by name through [`var`]. A project or user
/// variable missing here would be read from the environment in shared mode —
/// `settings_catalog_test` keeps the list and the code in step.
pub static CATALOG: &[SettingDef] = &[
    // ---- connectors ---------------------------
    project(
        "KORESTRA_CONNECTOR_GITHUB",
        Kind::Switch,
        GROUP_CONNECTORS,
        "GitHub",
        "This project reads GitHub.",
    ),
    project(
        "KORESTRA_CONNECTOR_ATLASSIAN",
        Kind::Switch,
        GROUP_CONNECTORS,
        "Atlassian (Jira and Confluence)",
        "This project reads Jira and Confluence.",
    ),
    project(
        "KORESTRA_CONNECTOR_SLACK",
        Kind::Switch,
        GROUP_CONNECTORS,
        "Slack",
        "This project reads Slack.",
    ),
    project(
        "KORESTRA_CONNECTOR_GOOGLE_DRIVE",
        Kind::Switch,
        GROUP_CONNECTORS,
        "Google Drive",
        "This project reads Google Drive.",
    ),
    project(
        "KORESTRA_CONNECTOR_GOOGLE_CHAT",
        Kind::Switch,
        GROUP_CONNECTORS,
        "Google Chat",
        "This project reads Google Chat.",
    ),
    // ---- the project's logins (shared mode; local mode: Connectors) ---------
    project_secret(
        "GITHUB_TOKEN",
        GROUP_SOURCES,
        "GitHub token",
        "A read-only GitHub token (fine-grained: Contents, Issues, Pull requests, Actions, \
         Metadata — read; classic: repo or public_repo, read:org).",
    ),
    project_secret(
        "GITHUB_OAUTH",
        GROUP_SOURCES,
        "GitHub sign-in",
        "Set by Sign in with GitHub.",
    ),
    project(
        "ATLASSIAN_SITE",
        Kind::Text,
        GROUP_SOURCES,
        "Atlassian site",
        "Your Jira/Confluence site without https://, e.g. acme.atlassian.net.",
    ),
    project(
        "ATLASSIAN_EMAIL",
        Kind::Text,
        GROUP_SOURCES,
        "Atlassian email",
        "The email of the Atlassian account whose API token is below.",
    ),
    project_secret(
        "ATLASSIAN_TOKEN",
        GROUP_SOURCES,
        "Atlassian API token",
        "An API token from id.atlassian.com → Security → API tokens. Its account's read \
         permissions apply.",
    ),
    project_secret(
        "ATLASSIAN_OAUTH",
        GROUP_SOURCES,
        "Atlassian sign-in",
        "Set by Sign in with Atlassian.",
    ),
    project_secret(
        "SLACK_BOT_TOKEN",
        GROUP_SOURCES,
        "Slack bot token",
        "A bot token (xoxb-…) of a Slack app invited to the channels this project reads.",
    ),
    project(
        "SLACK_TEAM_ID",
        Kind::Text,
        GROUP_SOURCES,
        "Slack team id",
        "The workspace id (T0123456789).",
    ),
    project_secret(
        "SLACK_PROJECT_USER_TOKEN",
        GROUP_SOURCES,
        "Project admin's Slack user token",
        concat!("Your own Slack user token (xoxp-…): the project reads Slack as you — every channel you \
         are in, private ones included — beside the bot. Your DMs and group DMs only when the \
         project turns them on (Sources → Where ", korestra_domain::product!(), " looks)."),
    ),
    project_secret(
        "SLACK_PROJECT_OAUTH",
        GROUP_SOURCES,
        "Project admin's Slack sign-in",
        "Set by Sign in with Slack.",
    ),
    project_secret(
        "GOOGLE_DRIVE_OAUTH",
        GROUP_SOURCES,
        "Google Drive sign-in",
        "Set by Sign in with Google.",
    ),
    project_secret(
        "GOOGLE_DRIVE_SERVICE_ACCOUNT",
        GROUP_SOURCES,
        "Google Drive service account key",
        "A service account's JSON key: the project's own Google identity.",
    ),
    project(
        "GOOGLE_DRIVE_SUBJECT",
        Kind::Text,
        GROUP_SOURCES,
        "Google Drive: act as",
        "Optional: the Workspace user the service account acts as (domain-wide delegation).",
    ),
    project_secret(
        "GOOGLE_CHAT_OAUTH",
        GROUP_SOURCES,
        "Google Chat sign-in",
        "Set by Sign in with Google.",
    ),
    project_secret(
        "GOOGLE_CHAT_SERVICE_ACCOUNT",
        GROUP_SOURCES,
        "Google Chat service account key",
        "A service account's JSON key: the project's own Google identity.",
    ),
    project(
        "GOOGLE_CHAT_SUBJECT",
        Kind::Text,
        GROUP_SOURCES,
        "Google Chat: act as",
        "The Workspace user the service account acts as (domain-wide delegation).",
    ),
    // ---- the chats' cache ------------------------------------------------------------
    mine(
        "MY_LLM_CACHE_TTL",
        Kind::Choice(CACHE_TTLS),
        false,
        "Your prompt cache lifetime",
        "How long your chats and custom-agent runs stay cached between your messages, where \
         the model offers a choice (Claude 4.5 onward) — whichever model answers you. Default \
         1h; 5m writes cost less but expire sooner. The project agent uses the project's.",
    ),
    // ---- the model ---------------------------------------------------------------
    project(
        "LLM_PROVIDER",
        Kind::Choice(PROVIDERS),
        GROUP_MODEL,
        "Provider",
        "openai = any OpenAI-compatible endpoint (base URL + API key); bedrock = Amazon \
         Bedrock (API key + region). Unset: openai when a base URL is set.",
    ),
    project(
        "LLM_CHAT_PROVIDER",
        Kind::Choice(PROVIDERS),
        GROUP_MODEL,
        "Chat provider",
        "The provider chat uses; unset = the provider above.",
    ),
    project(
        "LLM_BASE_URL",
        Kind::Url,
        GROUP_MODEL,
        "Base URL",
        "The OpenAI-compatible endpoint, e.g. https://api.openai.com/v1.",
    ),
    project(
        "KORESTRA_LOCAL_MODEL_NAME",
        Kind::Text,
        GROUP_MODEL,
        "Local model name",
        "A name for a local OpenAI-compatible endpoint, such as Ollama. Shown in the model picker.",
    ),
    project(
        "KORESTRA_LOCAL_MODEL_URL",
        Kind::Url,
        GROUP_MODEL,
        "Local model address",
        "When set, this project — chat and background runs — sends prompts only here, never to a cloud endpoint. Example: http://127.0.0.1:11434/v1.",
    ),
    project(
        "KORESTRA_LOCAL_MODEL_ID",
        Kind::Text,
        GROUP_MODEL,
        "Local model id",
        "The model id on that local endpoint. When the address is set, this is the model that is called.",
    ),
    project_secret(
        "KORESTRA_LOCAL_MODEL_KEY",
        GROUP_MODEL,
        "Local model key",
        "Optional. Many local endpoints ignore it; empty sends the word local.",
    ),
    project_secret(
        "LLM_API_KEY",
        GROUP_MODEL,
        "API key",
        "The endpoint's API key (on Bedrock, used when no Bedrock API key is set).",
    ),
    project_secret(
        "AWS_BEARER_TOKEN_BEDROCK",
        GROUP_MODEL,
        "Bedrock API key",
        "An Amazon Bedrock API key.",
    ),
    project(
        "AWS_REGION",
        Kind::Text,
        GROUP_MODEL,
        "AWS region",
        "The Bedrock region, e.g. us-east-1.",
    ),
    project(
        "BEDROCK_REGION",
        Kind::Text,
        GROUP_MODEL,
        "Bedrock region",
        "Overrides AWS region for Bedrock alone.",
    ),
    project(
        "AWS_DEFAULT_REGION",
        Kind::Text,
        GROUP_MODEL,
        "AWS default region",
        "Used when neither region above is set.",
    ),
    project(
        "BEDROCK_ENDPOINT",
        Kind::Url,
        GROUP_MODEL,
        "Bedrock runtime endpoint",
        "Host override (a VPC endpoint).",
    ),
    project(
        "BEDROCK_CONTROL_ENDPOINT",
        Kind::Url,
        GROUP_MODEL,
        "Bedrock control endpoint",
        "Host override for the model list.",
    ),
    project(
        "BEDROCK_MANTLE_ENDPOINT",
        Kind::Url,
        GROUP_MODEL,
        "Bedrock mantle endpoint",
        "Host override where GPT models on Bedrock search the web.",
    ),
    project(
        "LLM_MODEL",
        Kind::Text,
        GROUP_MODEL,
        "Model",
        "The model for the project agent, Review and memory rewrites (an id the provider \
         lists).",
    ),
    project(
        "LLM_CHAT_MODEL",
        Kind::Text,
        GROUP_MODEL,
        "Chat model",
        "The model chat starts with; unset = the model above.",
    ),
    project(
        "LLM_CHAT_MODELS",
        Kind::Text,
        GROUP_MODEL,
        "Chat models offered",
        "Comma-separated: the only models the chat screen may offer. Unset: every listed model.",
    ),
    project(
        "KORESTRA_REMOTE_EGRESS",
        Kind::Choice(&["internal", "confidential"]),
        GROUP_AGENT,
        "What may be sent to the model",
        "internal (the shared default): Slack direct messages, group DMs, private channels, \
         and Google Chat direct messages and group chats are withheld. confidential: they are \
         sent. Local mode sends them unless this is internal.",
    ),
    project(
        "LLM_REASONING_EFFORT",
        Kind::Choice(EFFORTS),
        GROUP_MODEL,
        "Reasoning effort",
        "For the agent and memory rewrites.",
    ),
    project(
        "LLM_CHAT_REASONING_EFFORT",
        Kind::Choice(EFFORTS),
        GROUP_MODEL,
        "Chat reasoning effort",
        "Chat's default; the chat screen can change it per message.",
    ),
    project(
        "LLM_CONTEXT_TOKENS",
        Kind::Number {
            min: 1_000,
            max: 10_000_000,
        },
        GROUP_MODEL,
        "Context window",
        "In tokens, when the provider's model list does not say. Default 256 000; \
         Amazon Bedrock 1 000 000.",
    ),
    project(
        "LLM_CHAT_CONTEXT_TOKENS",
        Kind::Number {
            min: 1_000,
            max: 10_000_000,
        },
        GROUP_MODEL,
        "Chat context window",
        "Chat's, when it differs.",
    ),
    project(
        "LLM_CACHE_TTL",
        Kind::Choice(CACHE_TTLS),
        GROUP_MODEL,
        "Agent's prompt cache lifetime",
        "How long the project agent's runs (scheduled or started) and other work for the \
         project stay cached, where the model offers a choice (Claude 4.5 onward). Default 1h; \
         5m writes cost less but expire sooner. Other models keep their provider's own \
         lifetime.",
    ),
    project(
        "LLM_MAX_OUTPUT_TOKENS",
        Kind::Number {
            min: 256,
            max: 1_000_000,
        },
        GROUP_MODEL,
        "Longest answer",
        "Tokens reserved for one answer. Default 8 192.",
    ),
    project(
        "LLM_TIMEOUT_SECS",
        Kind::Number {
            min: 10,
            max: 7_200,
        },
        GROUP_MODEL,
        "Call timeout",
        "Seconds a call may wait (for a streamed reply: how long it may go quiet). Default 300.",
    ),
    project(
        "LLM_STREAM_TIMEOUT_SECS",
        Kind::Number {
            min: 10,
            max: 86_400,
        },
        GROUP_MODEL,
        "Longest streamed reply",
        "Seconds a streamed reply may take in all. Default 1 800.",
    ),
    project(
        "LLM_TOKEN_BUDGET",
        Kind::Text,
        GROUP_MODEL,
        "Token cap per agent run",
        "A run that reaches it stops cleanly. Unset, 0 or off = no limit.",
    ),
    project(
        "LLM_CHAT_TOKEN_BUDGET",
        Kind::Text,
        GROUP_MODEL,
        "Token cap per chat turn",
        "Unset, 0 or off = no limit.",
    ),
    project(
        "KORESTRA_WEB_SEARCH",
        Kind::Text,
        GROUP_MODEL,
        "Model web search",
        "on | off | a search tool type the endpoint offers. Unset: off in shared mode. Sends \
         the model's query to the provider's search engine.",
    ),
    project(
        "BEDROCK_WEB_SEARCH_EXTERNAL",
        Kind::Switch,
        GROUP_MODEL,
        "Bedrock search reaches the open web",
        "Off by default.",
    ),
    project(
        "LLM_PRICE_INPUT_PER_MTOK",
        Kind::Text,
        GROUP_PRICES,
        "Input price",
        "US $ per million input tokens of the model. Unset: the provider's list, then LiteLLM's.",
    ),
    project(
        "LLM_PRICE_OUTPUT_PER_MTOK",
        Kind::Text,
        GROUP_PRICES,
        "Output price",
        "US $ per million output tokens.",
    ),
    project(
        "LLM_PRICE_CACHE_READ_PER_MTOK",
        Kind::Text,
        GROUP_PRICES,
        "Cache read price",
        "US $ per million cached input tokens read.",
    ),
    project(
        "LLM_PRICE_CACHE_WRITE_PER_MTOK",
        Kind::Text,
        GROUP_PRICES,
        "Cache write price",
        "US $ per million input tokens written to the cache (the 5-minute cache).",
    ),
    project(
        "LLM_PRICE_CACHE_WRITE_1H_PER_MTOK",
        Kind::Text,
        GROUP_PRICES,
        "One-hour cache write price",
        "US $ per million input tokens written to Claude's one-hour cache. Unset: LiteLLM's \
         list, else twice the input price.",
    ),
    project(
        "LLM_CHAT_PRICE_INPUT_PER_MTOK",
        Kind::Text,
        GROUP_PRICES,
        "Chat input price",
        "The same for the chat model.",
    ),
    project(
        "LLM_CHAT_PRICE_OUTPUT_PER_MTOK",
        Kind::Text,
        GROUP_PRICES,
        "Chat output price",
        "",
    ),
    project(
        "LLM_CHAT_PRICE_CACHE_READ_PER_MTOK",
        Kind::Text,
        GROUP_PRICES,
        "Chat cache read price",
        "",
    ),
    project(
        "LLM_CHAT_PRICE_CACHE_WRITE_PER_MTOK",
        Kind::Text,
        GROUP_PRICES,
        "Chat cache write price",
        "",
    ),
    project(
        "LLM_CHAT_PRICE_CACHE_WRITE_1H_PER_MTOK",
        Kind::Text,
        GROUP_PRICES,
        "Chat one-hour cache write price",
        "",
    ),
    // ---- search and RAG embeddings -----------------------------------------------
    project(
        "RAG_EMBEDDING_CREDENTIAL_SOURCE",
        Kind::Choice(&["existing", "openai", "bedrock", "local"]),
        GROUP_RAG,
        "Embedding credentials",
        "existing (default): reuse this project's existing model credentials and only pick an \
         embedding model; openai / bedrock / local: use separate credentials for embeddings.",
    ),
    project(
        "RAG_EMBEDDING_MODEL",
        Kind::Text,
        GROUP_RAG,
        "Embedding model",
        "The embedding model used when Hybrid RAG is enabled (only embedding models from the \
         provider are offered).",
    ),
    project(
        "RAG_EMBEDDING_BASE_URL",
        Kind::Url,
        GROUP_RAG,
        "Embedding base URL",
        "OpenAI-compatible or local endpoint for embeddings, e.g. https://api.openai.com/v1 or \
         http://127.0.0.1:11434/v1.",
    ),
    project_secret(
        "RAG_EMBEDDING_API_KEY",
        GROUP_RAG,
        "Embedding API key",
        "API key for the separate OpenAI-compatible (or optional local) embedding endpoint.",
    ),
    project_secret(
        "RAG_EMBEDDING_BEDROCK_API_KEY",
        GROUP_RAG,
        "Embedding Bedrock API key",
        "Amazon Bedrock API key for separate Bedrock embedding credentials.",
    ),
    project(
        "RAG_EMBEDDING_AWS_REGION",
        Kind::Text,
        GROUP_RAG,
        "Embedding AWS region",
        "The AWS region for separate Bedrock embedding credentials, e.g. us-east-1.",
    ),
    project(
        "RAG_EMBEDDING_BEDROCK_ENDPOINT",
        Kind::Url,
        GROUP_RAG,
        "Embedding Bedrock runtime endpoint",
        "Optional host override (VPC endpoint) for Bedrock embedding calls.",
    ),
    project(
        "RAG_EMBEDDING_BEDROCK_CONTROL_ENDPOINT",
        Kind::Url,
        GROUP_RAG,
        "Embedding Bedrock control endpoint",
        "Optional host override for listing Bedrock embedding models.",
    ),
    project(
        "RAG_EMBEDDING_DIMENSIONS",
        Kind::Number { min: 64, max: 4_096 },
        GROUP_RAG,
        "Embedding dimensions",
        "Optional output vector dimension for models that support configurable dimensions (e.g. \
         text-embedding-3-*, amazon.titan-embed-text-v2:0). Leave empty for the model default.",
    ),
    project(
        "RAG_EMBEDDING_PRICE_INPUT_PER_MTOK",
        Kind::Text,
        GROUP_RAG,
        "Embedding input price",
        "US $ per million input tokens for the embedding model. Unset: the provider's list, then \
         LiteLLM's price list.",
    ),
    // ---- the agent and chat ------------------------------------------------------
    project(
        "KORESTRA_AUTO_APPROVE",
        Kind::Switch,
        GROUP_AGENT,
        "Publish statements that conflict with nothing",
        "Local mode: on unless set off. Shared mode: off unless set on. Off: every statement \
         waits for approval.",
    ),
    project(
        "KORESTRA_WIDE_SEARCH",
        Kind::Switch,
        GROUP_AGENT,
        "Read beyond the links",
        "When the project searches everywhere, the agent may read everything this project's \
         credentials reach. Off keeps it inside the links.",
    ),
    project(
        "KORESTRA_AGENT_SCHEDULE",
        Kind::Switch,
        GROUP_AGENT,
        "Scheduled agent runs",
        "Off: the agent runs only when started.",
    ),
    project(
        "KORESTRA_AUTO_DISTILL",
        Kind::Switch,
        GROUP_AGENT,
        "Scheduled agent runs (older name)",
        "Older name of the switch above.",
    ),
    project(
        "KORESTRA_AGENT_MAX_STEPS",
        Kind::Number { min: 1, max: 1_000 },
        GROUP_AGENT,
        "Agent steps per run",
        "Default 150.",
    ),
    project(
        "KORESTRA_AGENT_COMPACT_AT_PERCENT",
        Kind::Number { min: 10, max: 100 },
        GROUP_AGENT,
        "Compact the agent's context at",
        "Percent of the model's context window; default 80.",
    ),
    project(
        "KORESTRA_AGENT_CLEAR_AT_PERCENT",
        Kind::Number { min: 0, max: 100 },
        GROUP_AGENT,
        "Clear old tool results at",
        "Percent of the model's context window; default 30. 0 = never (only compaction removes them).",
    ),
    project(
        "KORESTRA_AGENT_CONTINUE_RUNS",
        Kind::Number { min: 0, max: 100 },
        GROUP_AGENT,
        "Runs in a row on a backlog",
        "Default 10; 0 = off.",
    ),
    project(
        "KORESTRA_REFERENCE_EVERY_MINUTES",
        Kind::Number {
            min: 1,
            max: 100_000,
        },
        GROUP_AGENT,
        "Reference search interval",
        "Minutes before a source is searched again. Default 60.",
    ),
    project(
        "KORESTRA_NOTIFY",
        Kind::Switch,
        GROUP_AGENT,
        "Desktop notifications",
        concat!("Local mode: notify-send / D-Bus on the machine running ", korestra_domain::product!(), "."),
    ),
    project(
        "KORESTRA_WEB_FETCH",
        Kind::Choice(&["on", "off", "private"]),
        GROUP_AGENT,
        "Read web pages",
        "Chat and the agent read public web pages and API answers. Unset: off in shared mode. \
         private also reaches private addresses: the server's (needs KORESTRA_ALLOW_PRIVATE_FETCH \
         on it).",
    ),
    project(
        "KORESTRA_CHAT_COMMAND_ALLOW",
        Kind::Text,
        GROUP_AGENT,
        "Commands a chat may run",
        "Prefixes, one per line (or comma separated): a chat's command runs only when every part \
         of it begins with one (e.g. git status, kubectl get), and the person still allows each. \
         Empty: any command, once allowed. A custom agent has its own list.",
    ),
    project(
        "KORESTRA_CHAT_MESSAGE_CHARS",
        Kind::Number {
            min: 1_000,
            max: 400_000,
        },
        GROUP_AGENT,
        "Longest chat message",
        "Characters; default 100 000.",
    ),
    project(
        "KORESTRA_CHAT_MAX_CALLS",
        Kind::Number { min: 1, max: 150 },
        GROUP_AGENT,
        "Model calls per chat question",
        "Each call may use tools; the last one must answer. Default 20.",
    ),
    project(
        "KORESTRA_CHAT_BRIEF_TOKENS",
        Kind::Number {
            min: 500,
            max: 1_000_000,
        },
        GROUP_AGENT,
        "Project brief per chat call",
        "Tokens; default 15 000.",
    ),
    project(
        "KORESTRA_CHAT_UPLOAD_MAX_MB",
        Kind::Number { min: 1, max: 1_024 },
        GROUP_AGENT,
        "Largest chat file",
        "MB; default 100.",
    ),
    project(
        "KORESTRA_MEDIA_INLINE_MAX_MB",
        Kind::Number { min: 1, max: 1_024 },
        GROUP_AGENT,
        "Media per model request",
        "MB of images, audio, video sent in one request; default 20.",
    ),
    project(
        "KORESTRA_SOURCE_IMAGES",
        Kind::Switch,
        GROUP_AGENT,
        "Images from sources",
        "On unless set off. Images in what is read (Slack, Jira, Confluence, GitHub, Google \
         Chat, Google Drive, web pages) go to a model that reads images: at most 4 a read, 16 a \
         turn. They are not screened.",
    ),
    project(
        "KORESTRA_SOURCE_FILES",
        Kind::Switch,
        GROUP_AGENT,
        "Files attached in sources",
        "On unless set off. Files attached to what is read (Slack messages, Jira issues, \
         Confluence pages, GitHub issues and pull requests, Google Chat messages) are listed, \
         and chat and the agents read them: PDF, Word, PowerPoint, spreadsheets, text, zip; up \
         to 20 MiB a file. Text that looks like a credential is withheld.",
    ),
    // ---- platform: always the environment ------------------------------------------
    platform("KORESTRA_DATABASE_URL"),
    platform("DATABASE_URL"),
    platform("KORESTRA_APP_DATABASE_URL"),
    platform("KORESTRA_DATA"),
    platform("KORESTRA_WEB_DIST"),
    platform("KORESTRA_SECRETS_KEY"),
    platform("KORESTRA_PORT"),
    platform("KORESTRA_BIND"),
    platform("KORESTRA_PUBLIC_URL"),
    platform("KORESTRA_OBJECT_MASTER_KEY"),
    platform("KORESTRA_MODE"),
    platform("KORESTRA_SELF_SIGNUP"),
    platform("KORESTRA_ALLOW_HTTP"),
    platform("KORESTRA_ALLOW_COMMAND_MCP"),
    // Readers for files with no text: commands the
    // operator runs, never a project's setting.
    platform("KORESTRA_OCR_COMMAND"),
    platform("KORESTRA_TRANSCRIBE_COMMAND"),
    platform("KORESTRA_CONVERT_COMMAND"),
    platform("KORESTRA_READER_TIMEOUT_SECS"),
    platform("KORESTRA_ALLOW_PRIVATE_FETCH"),
    platform("KORESTRA_WORKER"),
    platform("KORESTRA_SESSION_TTL_HOURS"),
    platform("KORESTRA_PRICE_LIST"),
    platform("KORESTRA_WORKER_INTERVAL_SECS"),
    // Stand-ins for the providers' addresses (a test, a proxy).
    platform("KORESTRA_GITHUB_API"),
    platform("KORESTRA_ATLASSIAN_API"),
    platform("KORESTRA_ATLASSIAN_GATEWAY"),
    platform("KORESTRA_GOOGLE_USERINFO"),
    platform("KORESTRA_GOOGLE_API"),
    platform("KORESTRA_GOOGLE_TOKEN_URL"),
    platform("KORESTRA_GITHUB_TOKEN_URL"),
    platform("KORESTRA_ATLASSIAN_TOKEN_URL"),
    platform("KORESTRA_SLACK_TOKEN_URL"),
    // The scopes a sign-in asks for, beside the read-only defaults.
    platform("KORESTRA_GITHUB_OAUTH_SCOPES"),
    platform("KORESTRA_ATLASSIAN_OAUTH_SCOPES"),
    platform("KORESTRA_SLACK_OAUTH_SCOPES"),
    platform("KORESTRA_GOOGLE_OAUTH_SCOPES"),
    platform("KORESTRA_CHAT_HEARTBEAT_SECS"),
    platform("KORESTRA_MCP_CONNECTOR_TOOLS"),
    platform("KORESTRA_URL"),
    platform("KORESTRA_TOKEN"),
    platform("KORESTRA_MCP_TOKEN_FILE"),
    platform("SLACK_URL"),
    platform("TZ"),
];

/// A setting by name: as the installed layers define it, else as the crate's
/// catalog does.
pub fn def(name: &str) -> Option<&'static SettingDef> {
    layers()
        .catalog()
        .iter()
        .find(|d| d.name == name)
        .or_else(|| CATALOG.iter().find(|d| d.name == name))
}

/// Every setting: the crate's catalog in its order, each as the installed
/// layers define it when they do, then what the layers add.
pub fn all_defs() -> impl Iterator<Item = &'static SettingDef> {
    let more = layers().catalog();
    CATALOG
        .iter()
        .map(move |d| more.iter().find(|m| m.name == d.name).unwrap_or(d))
        .chain(
            more.iter()
                .filter(|m| !CATALOG.iter().any(|d| d.name == m.name)),
        )
}

/// The settings a project admin sets (shared mode), in screen order.
pub fn project_defs() -> impl Iterator<Item = &'static SettingDef> {
    all_defs().filter(|d| d.scope == Scope::Project)
}

/// The settings kept for one person: what the installed layers add first,
/// then the
/// crate's.
pub fn user_defs() -> impl Iterator<Item = &'static SettingDef> {
    layers()
        .catalog()
        .iter()
        .chain(CATALOG.iter())
        .filter(|d| d.scope == Scope::User)
}

// ---------------------------------------------------------------------------
// Where a value comes from
// ---------------------------------------------------------------------------

/// Where the project's model comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ModelSource {
    #[default]
    Project,
    Organization,
}

/// The layer a value came from, for the pages that show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    /// The environment of the process.
    Environment,
    /// The project's stored values.
    Project,
    /// The organization's stored values.
    Organization,
    /// A layer an embedding program adds, by name.
    Other(&'static str),
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Layer::Environment => "environment",
            Layer::Project => "project",
            Layer::Organization => "organization",
            Layer::Other(name) => name,
        }
    }
}

/// Answers settings by name for one place: the process outside any project,
/// or one project.
///
/// [`var`] asks the source of the project a task works on, or, outside any
/// project, the source the installed [`SettingsLayers`] name for the process.
/// Whether the environment is read is the source's own business.
pub trait SettingsSource: Send + Sync + 'static {
    /// The value of `name`, a setting of `scope` in the catalog. An empty
    /// value counts as unset.
    fn get(&self, name: &str, scope: Scope) -> Option<String>;

    /// The layer [`get`](Self::get) answers `name` from; `None` when unset.
    fn layer(&self, name: &str, scope: Scope) -> Option<Layer>;

    /// Whether this is an installation without sign-in, run by the person
    /// it serves: the less strict defaults apply. (No source reads a
    /// project's or a person's setting from the environment.)
    fn environment(&self) -> bool;

    /// Whose login `connector` reads with.
    fn holder(&self, connector: &crate::connectors::Connector) -> Holder;

    /// Whether the login `connector` reads with belongs to whoever is asking.
    /// Private conversations are read only with such a login.
    fn asker_holds_login(&self, connector: &crate::connectors::Connector) -> bool;

    /// Where the model's endpoint comes from, in a word: `project`,
    /// `organization`, or a word of the source's own.
    fn model_source(&self) -> &'static str;

    /// The same place without what is particular to the person asking: what
    /// work started from their request but running on its own uses.
    fn impersonal(&self) -> Arc<dyn SettingsSource>;

    /// When these settings name no model: why, in words for people, and the
    /// error code a chat turn is refused with (`None`: the turn is answered
    /// without a model). `None`: nothing of the source's own to say.
    fn missing_model(&self) -> Option<MissingModel> {
        None
    }

    /// What the source adds to the description of the chat models.
    fn model_notes(&self) -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }

    /// The source itself, for a program that supplied it and needs it back.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Why the settings in force name no model ([`SettingsSource::missing_model`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingModel {
    /// In words for people.
    pub note: String,
    /// The error code a chat turn is refused with; `None`: the turn is
    /// answered without a model.
    pub refuse: Option<&'static str>,
}

/// Why the settings in force name no model, when their source says.
pub fn missing_model() -> Option<MissingModel> {
    current_source().and_then(|s| s.missing_model())
}

/// Which sources a process uses. Installed once at start ([`install`]).
#[async_trait::async_trait]
pub trait SettingsLayers: Send + Sync + 'static {
    /// What answers outside any project.
    fn ambient(&self) -> Arc<dyn SettingsSource>;

    /// What answers for work on `project` from its stored values, and in
    /// `person`'s own turn when one is named.
    async fn for_project(
        &self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        person: Option<Uuid>,
    ) -> Result<ProjectScope, String>;

    /// `scope` for `person`'s own turn in it.
    async fn for_person(
        &self,
        scope: ProjectScope,
        pool: &PgPool,
        tenant: Uuid,
        person: Uuid,
    ) -> ProjectScope;

    /// Settings these layers read beyond the crate's [`CATALOG`], and the
    /// crate's own as these layers define them (an entry of the same name
    /// replaces the crate's).
    fn catalog(&self) -> &'static [SettingDef] {
        &[]
    }

    /// A setting's help as a screen of a process serving with sign-in
    /// (`shared`) or without shows it, when these layers word it.
    fn screen_help(&self, _def: &SettingDef, _shared: bool) -> Option<&'static str> {
        None
    }

    /// Refuse `value` for `def` before it is stored for a project or an
    /// organization where people sign in.
    fn check(&self, _def: &SettingDef, _value: Option<&str>) -> Result<(), String> {
        Ok(())
    }

    /// Whether `name` is a setting only a project people sign in to has.
    fn team_only(&self, _name: &str) -> bool {
        false
    }

    /// The person this installation serves without sign-in, once their
    /// identity is stored: layers that keep something of theirs read it from
    /// now on.
    fn local_owner(&self, _pool: &PgPool, _tenant: Uuid, _principal: Uuid) {}

    /// Where a connector sign-in `for_whom` (other than `project`) by
    /// `principal` keeps its tokens. `None`: there is no such place here.
    fn sign_in_place(
        &self,
        _for_whom: &str,
        _tenant: Uuid,
        _principal: Uuid,
    ) -> Option<Arc<dyn LoginPlace>> {
        None
    }
}

fn set_in(map: &HashMap<String, String>, name: &str) -> Option<String> {
    map.get(name).filter(|v| !v.trim().is_empty()).cloned()
}

/// Outside any project, without sign-in: nothing a project or a person sets
/// answers — those are stored and set in the app. ([`var`] reads the
/// machine's own settings from the environment directly.)
pub struct Environment;

impl SettingsSource for Environment {
    fn get(&self, _name: &str, _scope: Scope) -> Option<String> {
        None
    }

    fn layer(&self, _name: &str, _scope: Scope) -> Option<Layer> {
        None
    }

    fn environment(&self) -> bool {
        true
    }

    fn holder(&self, _connector: &crate::connectors::Connector) -> Holder {
        Holder::Install
    }

    fn asker_holds_login(&self, _connector: &crate::connectors::Connector) -> bool {
        true
    }

    fn model_source(&self) -> &'static str {
        "project"
    }

    fn impersonal(&self) -> Arc<dyn SettingsSource> {
        Arc::new(Environment)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Outside any project where people sign in: nothing a project or a person
/// sets is answered, and never from the environment.
pub struct NoProject;

impl SettingsSource for NoProject {
    fn get(&self, _name: &str, _scope: Scope) -> Option<String> {
        None
    }

    fn layer(&self, _name: &str, _scope: Scope) -> Option<Layer> {
        None
    }

    fn environment(&self) -> bool {
        false
    }

    fn holder(&self, _connector: &crate::connectors::Connector) -> Holder {
        Holder::Nobody
    }

    fn asker_holds_login(&self, _connector: &crate::connectors::Connector) -> bool {
        false
    }

    fn model_source(&self) -> &'static str {
        "environment"
    }

    fn impersonal(&self) -> Arc<dyn SettingsSource> {
        Arc::new(NoProject)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A project without sign-in: what it set for itself on its Settings page.
#[derive(Clone)]
pub struct LocalProject {
    values: Arc<HashMap<String, String>>,
}

impl SettingsSource for LocalProject {
    fn get(&self, name: &str, scope: Scope) -> Option<String> {
        (scope != Scope::User)
            .then(|| set_in(&self.values, name))
            .flatten()
    }

    fn layer(&self, name: &str, scope: Scope) -> Option<Layer> {
        self.get(name, scope).map(|_| Layer::Project)
    }

    fn environment(&self) -> bool {
        true
    }

    fn holder(&self, _connector: &crate::connectors::Connector) -> Holder {
        Holder::Install
    }

    fn asker_holds_login(&self, _connector: &crate::connectors::Connector) -> bool {
        true
    }

    fn model_source(&self) -> &'static str {
        "project"
    }

    fn impersonal(&self) -> Arc<dyn SettingsSource> {
        Arc::new(self.clone())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A team's project: what its administrators stored for it, over the
/// organization's model when the project names none. Every member's turn
/// reads with these values; the environment is never read.
#[derive(Clone)]
pub struct TeamProject {
    tenant: Uuid,
    project: Option<Uuid>,
    values: Arc<HashMap<String, String>>,
    /// The names `values` took from the organization's model.
    from_org: Arc<HashSet<String>>,
    pool: Option<PgPool>,
}

impl TeamProject {
    /// The project uses this connector (`KORESTRA_CONNECTOR_<ID>` is on).
    fn connector_enabled(&self, connector: &crate::connectors::Connector) -> bool {
        self.values
            .get(&connector.enable_setting())
            .is_some_and(|v| v.trim() == "on")
    }
}

impl SettingsSource for TeamProject {
    fn get(&self, name: &str, scope: Scope) -> Option<String> {
        if let Some((connector, cred)) = crate::connectors::credential(name) {
            // Nothing when the project does not use the connector.
            if !self.connector_enabled(connector) {
                return None;
            }
            return set_in(&self.values, cred.project);
        }
        if scope == Scope::User {
            return None;
        }
        set_in(&self.values, name)
    }

    fn layer(&self, name: &str, scope: Scope) -> Option<Layer> {
        self.get(name, scope)?;
        Some(if self.from_org.contains(name) {
            Layer::Organization
        } else {
            Layer::Project
        })
    }

    fn environment(&self) -> bool {
        false
    }

    fn holder(&self, connector: &crate::connectors::Connector) -> Holder {
        match (&self.pool, self.project) {
            (Some(pool), Some(project)) if self.connector_enabled(connector) => Holder::Project {
                pool: pool.clone(),
                tenant: self.tenant,
                project,
            },
            _ => Holder::Nobody,
        }
    }

    fn asker_holds_login(&self, _connector: &crate::connectors::Connector) -> bool {
        // The project's logins are the project's, whoever asks.
        false
    }

    fn model_source(&self) -> &'static str {
        if self.from_org.is_empty() {
            "project"
        } else {
            "organization"
        }
    }

    fn impersonal(&self) -> Arc<dyn SettingsSource> {
        Arc::new(self.clone())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Settings from a project's stored values and its organization's, with no
/// layer beyond them.
pub struct StoredLayers {
    ambient: Arc<dyn SettingsSource>,
}

impl StoredLayers {
    /// For a process whose operator configures it through the environment.
    pub fn without_sign_in() -> Self {
        Self {
            ambient: Arc::new(Environment),
        }
    }

    /// For a process where people sign in.
    pub fn team() -> Self {
        Self {
            ambient: Arc::new(NoProject),
        }
    }
}

#[async_trait::async_trait]
impl SettingsLayers for StoredLayers {
    fn ambient(&self) -> Arc<dyn SettingsSource> {
        self.ambient.clone()
    }

    async fn for_project(
        &self,
        pool: &PgPool,
        tenant: Uuid,
        project: Uuid,
        person: Option<Uuid>,
    ) -> Result<ProjectScope, String> {
        let mut values = load_project(pool, tenant, project).await?;
        let from_org = org_model_into(pool, tenant, &mut values, |_| true).await?;
        let source = TeamProject {
            tenant,
            project: Some(project),
            values: Arc::new(values),
            from_org: Arc::new(from_org),
            pool: Some(pool.clone()),
        };
        Ok(ProjectScope::from_source(
            tenant,
            Some(project),
            person,
            Some(pool.clone()),
            Arc::new(source),
        ))
    }

    async fn for_person(
        &self,
        scope: ProjectScope,
        pool: &PgPool,
        _tenant: Uuid,
        person: Uuid,
    ) -> ProjectScope {
        scope.with_principal(person, pool.clone())
    }
}

static LAYERS: std::sync::RwLock<Option<Arc<dyn SettingsLayers>>> = std::sync::RwLock::new(None);

/// Install the settings layers this process uses. Done once at start, before
/// any setting is read; a later call replaces them.
pub fn install(layers: Arc<dyn SettingsLayers>) {
    if let Ok(mut l) = LAYERS.write() {
        *l = Some(layers);
    }
}

/// The installed layers: what [`install`] was given, else the ones a process
/// gets when none are named.
pub fn layers() -> Arc<dyn SettingsLayers> {
    if let Ok(l) = LAYERS.read() {
        if let Some(l) = l.as_ref() {
            return l.clone();
        }
    }
    static DEFAULT: std::sync::OnceLock<Arc<dyn SettingsLayers>> = std::sync::OnceLock::new();
    DEFAULT
        .get_or_init(|| Arc::new(StoredLayers::without_sign_in()))
        .clone()
}

/// How the layers of a process are chosen for the way it serves.
type Choose = fn(crate::parts::Mode) -> Arc<dyn SettingsLayers>;

static CHOSEN: std::sync::RwLock<Option<Choose>> = std::sync::RwLock::new(None);

/// Name the layers a process uses for each way to serve.
pub fn choose(layers: Choose) {
    if let Ok(mut c) = CHOSEN.write() {
        *c = Some(layers);
    }
}

/// Install the layers for a process serving in `mode`: the chosen ones, else
/// [`StoredLayers::for_mode`].
pub fn serve_as(mode: crate::parts::Mode) {
    let chosen = CHOSEN.read().ok().and_then(|c| *c);
    install(match chosen {
        Some(layers) => layers(mode),
        None => StoredLayers::for_mode(mode),
    });
}

impl StoredLayers {
    /// The layers for a process serving in `mode`.
    pub fn for_mode(mode: crate::parts::Mode) -> Arc<dyn SettingsLayers> {
        match mode {
            crate::parts::Mode::Local => Arc::new(Self::without_sign_in()),
            crate::parts::Mode::Shared => Arc::new(Self::team()),
        }
    }
}

/// What answers outside any project.
fn ambient() -> Arc<dyn SettingsSource> {
    layers().ambient()
}

/// Whether, outside any project, settings come from the environment: an
/// installation the operator configures through it, without sign-in. Where
/// they do not, the stricter defaults apply.
pub fn from_environment() -> bool {
    ambient().environment()
}

/// Put the organization's model into a project's `values` when the project
/// names no endpoint of its own, the organization has one and `inherits`
/// says it may be used. The project's model ids, windows and prices still win.
/// Returns the names taken.
pub async fn org_model_into(
    pool: &PgPool,
    tenant: Uuid,
    values: &mut HashMap<String, String>,
    inherits: impl FnOnce(&HashMap<String, String>) -> bool,
) -> Result<HashSet<String>, String> {
    let mut taken = HashSet::new();
    if defines_endpoint(values) {
        return Ok(taken);
    }
    let org = load_org(pool, tenant).await?;
    if !inherits(&org) || !defines_endpoint(&org) {
        return Ok(taken);
    }
    for name in ENDPOINT_NAMES {
        values.remove(*name);
    }
    for name in MODEL_LAYER {
        if !values.contains_key(*name) {
            if let Some(v) = org.get(*name) {
                values.insert((*name).to_string(), v.clone());
                taken.insert((*name).to_string());
            }
        }
    }
    Ok(taken)
}

// ---------------------------------------------------------------------------
// The scope and the read
// ---------------------------------------------------------------------------

/// The settings in force for one project, and in a person's turn for that
/// person: who, where, and the [`SettingsSource`] that answers.
#[derive(Clone)]
pub struct ProjectScope {
    pub tenant: Uuid,
    pub project: Option<Uuid>,
    pub principal: Option<Uuid>,
    /// Where the organization's data is (`None` in scopes built by hand).
    pool: Option<PgPool>,
    source: Arc<dyn SettingsSource>,
}

impl std::fmt::Debug for ProjectScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectScope")
            .field("tenant", &self.tenant)
            .field("project", &self.project)
            .field("principal", &self.principal)
            .field("environment", &self.source.environment())
            .finish()
    }
}

impl ProjectScope {
    /// A scope `source` answers.
    pub fn from_source(
        tenant: Uuid,
        project: Option<Uuid>,
        principal: Option<Uuid>,
        pool: Option<PgPool>,
        source: Arc<dyn SettingsSource>,
    ) -> Self {
        Self {
            tenant,
            project,
            principal,
            pool,
            source,
        }
    }

    /// A team's project from values already loaded, in `principal`'s turn
    /// when one is named: the values answer, the environment never does.
    pub fn team(
        tenant: Uuid,
        project: Option<Uuid>,
        principal: Option<Uuid>,
        values: HashMap<String, String>,
    ) -> Self {
        Self {
            principal,
            ..Self::stored(tenant, project, values)
        }
    }

    /// Without sign-in: what one project set for itself, the environment for
    /// everything else.
    pub fn local(tenant: Uuid, project: Uuid, values: HashMap<String, String>) -> Self {
        Self::from_source(
            tenant,
            Some(project),
            None,
            None,
            Arc::new(LocalProject {
                values: Arc::new(values),
            }),
        )
    }

    /// A team's project from values already loaded: they answer, the
    /// environment never does.
    pub fn stored(tenant: Uuid, project: Option<Uuid>, values: HashMap<String, String>) -> Self {
        Self::from_source(
            tenant,
            project,
            None,
            None,
            Arc::new(TeamProject {
                tenant,
                project,
                values: Arc::new(values),
                from_org: Arc::new(HashSet::new()),
                pool: None,
            }),
        )
    }

    /// The source that answers.
    pub fn source(&self) -> &Arc<dyn SettingsSource> {
        &self.source
    }

    /// The same scope in `person`'s turn, with nothing of theirs added.
    pub fn with_principal(self, person: Uuid, pool: PgPool) -> Self {
        Self {
            principal: Some(person),
            pool: Some(pool),
            ..self
        }
    }

    fn get(&self, name: &str, scope: Scope) -> Option<String> {
        self.source.get(name, scope)
    }

    /// Whose login a connector reads with now.
    pub fn connector_holder(&self, connector: &crate::connectors::Connector) -> Holder {
        self.source.holder(connector)
    }

    /// Where the organization's data is (`None` in scopes built by hand).
    pub fn pool(&self) -> Option<PgPool> {
        self.pool.clone()
    }

    /// The same project, without what is particular to the person asking:
    /// what a background pass started from a person's request must run with.
    pub fn without_user(&self) -> Self {
        Self {
            principal: None,
            source: self.source.impersonal(),
            ..self.clone()
        }
    }

    /// Where this scope's model comes from, in a word.
    pub fn model_source(&self) -> &'static str {
        self.source.model_source()
    }
}

/// Whose model the calls made now use: `project` without sign-in (a model
/// is set on the project's Settings page there), else the word of the source
/// in force.
pub fn model_source() -> &'static str {
    match SCOPE.try_with(|s| (s.source.environment(), s.model_source())) {
        Ok((false, source)) => source,
        _ => "project",
    }
}

tokio::task_local! {
    static SCOPE: ProjectScope;
}

fn env(name: &str) -> Option<String> {
    korestra_domain::environment::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

/// Read a setting. Empty values count as unset, as they always did. Inside a
/// project the scope's source answers; outside, the installed layers' source
/// for the process; a setting of the machine always comes from the
/// environment.
pub fn var(name: &str) -> Option<String> {
    if crate::connectors::credential(name).is_some() {
        return match SCOPE.try_with(|s| s.get(name, Scope::Project)) {
            Ok(found) => found,
            Err(_) => ambient().get(name, Scope::Project),
        };
    }
    let Some(def) = def(name).filter(|d| d.scope != Scope::Platform) else {
        return env(name);
    };
    match SCOPE.try_with(|s| s.get(name, def.scope)) {
        Ok(found) => found,
        Err(_) => ambient().get(name, def.scope),
    }
}

/// Whether `connector` now reads with a login of the person asking: the
/// owner's without sign-in, never a login a project holds, whoever asks.
/// Private conversations are read only when this is true.
pub fn connector_is_own(connector: &str) -> bool {
    let Some(c) = crate::connectors::connector(connector) else {
        return false;
    };
    match SCOPE.try_with(|s| s.source.asker_holds_login(c)) {
        Ok(found) => found,
        Err(_) => ambient().asker_holds_login(c),
    }
}

/// [`connector_is_own`] for Slack.
pub fn slack_is_own() -> bool {
    connector_is_own("slack")
}

/// Whose login a connector reads with now: the install's (without sign-in),
/// a project's, or nobody's.
pub fn connector_holder(connector: &str) -> Holder {
    let Some(c) = crate::connectors::connector(connector) else {
        return Holder::Nobody;
    };
    match SCOPE.try_with(|s| s.connector_holder(c)) {
        Ok(h) => h,
        Err(_) => ambient().holder(c),
    }
}

/// Where a connector login is kept.
#[derive(Clone)]
pub enum Holder {
    /// Without sign-in: the owner's, in `connection_secrets`.
    Install,
    /// A project's, in `project_secrets`.
    Project {
        pool: PgPool,
        tenant: Uuid,
        project: Uuid,
    },
    /// Where another program keeps it ([`LoginPlace`]).
    Elsewhere {
        pool: PgPool,
        place: Arc<dyn LoginPlace>,
    },
    Nobody,
}

/// A place another program keeps connector logins in, for one holder: where
/// a sign-in stores its tokens and a refresh finds them.
#[async_trait::async_trait]
pub trait LoginPlace: Send + Sync + 'static {
    /// A name for the holder, unique among the places of a process.
    fn key(&self) -> String;

    /// The stored value of the login `cred` names, if the place keeps one.
    async fn load(&self, pool: &PgPool, cred: &crate::connectors::CredName) -> Option<String>;

    /// Keep it, or with `None` forget it.
    async fn store(
        &self,
        pool: &PgPool,
        cred: &crate::connectors::CredName,
        value: Option<&str>,
    ) -> Result<(), String>;

    /// The place itself, for the program that supplied it.
    fn as_any(&self) -> &dyn std::any::Any;
}

impl std::fmt::Debug for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Holder::Install => write!(f, "Install"),
            Holder::Project { project, .. } => write!(f, "Project({project})"),
            Holder::Elsewhere { place, .. } => write!(f, "Elsewhere({})", place.key()),
            Holder::Nobody => write!(f, "Nobody"),
        }
    }
}

/// The scope this task runs in where a signed-in server's stored values
/// answer, if any (a project without sign-in is not one).
pub fn current() -> Option<ProjectScope> {
    current_any().filter(|s| !s.source.environment())
}

/// Whatever scope is in force, a local project's too: what a spawned task
/// must carry.
fn current_any() -> Option<ProjectScope> {
    SCOPE.try_with(Clone::clone).ok()
}

/// The source in force for this task, if any.
pub fn current_source() -> Option<Arc<dyn SettingsSource>> {
    SCOPE.try_with(|s| s.source.clone()).ok()
}

/// Whether this task reads a signed-in server's stored project settings.
pub fn in_project_scope() -> bool {
    SCOPE.try_with(|s| !s.source.environment()).unwrap_or(false)
}

/// The project whose stored settings are in force.
pub fn current_project() -> Option<Uuid> {
    SCOPE
        .try_with(|s| s.project.filter(|_| !s.source.environment()))
        .ok()
        .flatten()
}

/// The current project scope in one person's turn: what that person's
/// chat turn runs with. `None` outside a scope of stored values.
pub async fn with_user(pool: &PgPool, tenant: Uuid, principal: Uuid) -> Option<ProjectScope> {
    let current = current()?;
    Some(layers().for_person(current, pool, tenant, principal).await)
}

/// The project whose MCP servers and tool switches apply: the scope's in
/// shared mode, the nil UUID (the whole install) in local mode.
pub fn scope_project() -> Uuid {
    current_project().unwrap_or(Uuid::nil())
}

/// Whether the server lets MCP servers that run commands be added
/// (`KORESTRA_ALLOW_COMMAND_MCP`; always in local mode).
pub fn command_mcp_allowed() -> bool {
    !in_project_scope()
        || matches!(
            env("KORESTRA_ALLOW_COMMAND_MCP").as_deref().map(str::trim),
            Some("on" | "1" | "true" | "yes")
        )
}

/// May a local project set this for itself? Its model and agent/chat
/// settings; never a source credential — those are the install's, on
/// Connections.
pub fn local_project_setting(def: &SettingDef) -> bool {
    def.scope == Scope::Project && def.group != GROUP_SOURCES && !layers().team_only(def.name)
}

/// Local mode: the scope with what `project` set for itself. `None` in a
/// shared process or when nothing can be read.
pub async fn local_scope(pool: &PgPool, tenant: Uuid, project: Uuid) -> Option<ProjectScope> {
    if !from_environment() {
        return None;
    }
    let mut values = match load_project(pool, tenant, project).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("project settings could not be read ({e})");
            return None;
        }
    };
    values.retain(|name, _| def(name).is_some_and(local_project_setting));
    Some(ProjectScope::local(tenant, project, values))
}

/// Local mode: run `f` with the project's own values (a no-op in a shared
/// process, whose callers build a project scope).
pub async fn in_local_project<F: Future>(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    f: F,
) -> F::Output {
    match local_scope(pool, tenant, project).await {
        Some(scope) => SCOPE.scope(scope, f).await,
        None => f.await,
    }
}

/// Local router: a request about a project runs with what that project set
/// for itself (and so does anything it starts).
pub async fn local_project_scope_layer(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let project = crate::platform::project_of(req.uri().path(), req.uri().query());
    match (project, state.pg.clone()) {
        (Some(project), Some(pool)) if state.shared.is_none() && !in_project_scope() => {
            let tenant = *state.local_context.tenant_id.as_uuid();
            in_local_project(&pool, tenant, project, next.run(req)).await
        }
        _ => next.run(req).await,
    }
}

/// Run `f` with `scope` in force.
pub async fn scoped<F: Future>(scope: ProjectScope, f: F) -> F::Output {
    SCOPE.scope(scope, f).await
}

/// Run `f` with `scope` in force when there is one.
pub async fn maybe_scoped<F: Future>(scope: Option<ProjectScope>, f: F) -> F::Output {
    match scope {
        Some(s) => SCOPE.scope(s, f).await,
        None => f.await,
    }
}

/// `tokio::spawn` that carries the current scope into the new task — a
/// background task that lost it would read nothing (shared) or the
/// environment (local). Every spawn in this crate goes through here
/// (`settings_spawn_test`).
pub fn spawn<F>(f: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match current_any() {
        Some(s) => tokio::spawn(SCOPE.scope(s, f)),
        None => tokio::spawn(f),
    }
}

/// `spawn_blocking` with the scope carried in.
pub fn spawn_blocking<F, R>(f: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    match current_any() {
        Some(s) => tokio::task::spawn_blocking(move || SCOPE.sync_scope(s, f)),
        None => tokio::task::spawn_blocking(f),
    }
}

// ---------------------------------------------------------------------------
// Storage (shared mode)
// ---------------------------------------------------------------------------

fn project_owner(project: Uuid) -> String {
    format!("project:{project}")
}

/// Cache of loaded project values: a request reads them, a save drops them.
type Loaded = (Instant, Arc<HashMap<String, String>>);
static CACHE: OnceLock<Mutex<HashMap<(Uuid, Uuid), Loaded>>> = OnceLock::new();
const CACHE_FOR: Duration = Duration::from_secs(15);

fn cache() -> &'static Mutex<HashMap<(Uuid, Uuid), Loaded>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Drop a project's cached values (after a change made outside `save_project`).
pub fn forget_project(tenant: Uuid, project: Uuid) {
    forget(tenant, project)
}

fn forget(tenant: Uuid, project: Uuid) {
    if let Ok(mut c) = cache().lock() {
        c.remove(&(tenant, project));
    }
}

/// A project's stored values, secrets opened. A secret that does not open
/// (another key) is left out — the settings screen says so.
pub async fn load_project(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<HashMap<String, String>, String> {
    if let Ok(c) = cache().lock() {
        if let Some((at, values)) = c.get(&(tenant, project)) {
            if at.elapsed() < CACHE_FOR {
                return Ok((**values).clone());
            }
        }
    }
    let mut out: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT name, value FROM project_settings WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .collect();
    let sealed: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT name, sealed FROM project_secrets WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    if !sealed.is_empty() {
        let key = crate::connections::secrets_key(false)?;
        let owner = project_owner(project);
        for (name, bytes) in sealed {
            if let Some(v) = crate::connections::open_with(&key, tenant, &owner, &name, &bytes) {
                out.insert(name, v);
            }
        }
    }
    if let Ok(mut c) = cache().lock() {
        c.insert((tenant, project), (Instant::now(), Arc::new(out.clone())));
    }
    Ok(out)
}

/// The names stored for a project and whether each secret opens.
async fn stored_project_names(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<(HashMap<String, String>, HashMap<String, bool>), String> {
    let plain: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT name, value FROM project_settings WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .collect();
    let sealed: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT name, sealed FROM project_secrets WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let key = crate::connections::secrets_key(false).ok();
    let owner = project_owner(project);
    let secrets = sealed
        .into_iter()
        .map(|(name, bytes)| {
            let opens = key
                .as_ref()
                .and_then(|k| crate::connections::open_with(k, tenant, &owner, &name, &bytes))
                .is_some();
            (name, opens)
        })
        .collect();
    Ok((plain, secrets))
}

/// Build the scope for a project, and for one person's turn, from the
/// installed layers.
pub async fn project_scope(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    principal: Option<Uuid>,
) -> Result<ProjectScope, String> {
    layers().for_project(pool, tenant, project, principal).await
}

/// The scope a shared-mode caller works in for `project`: `None` in local
/// mode (the environment answers).
pub async fn scope_for(
    state: &AppState,
    caller: &Caller,
    project: ProjectId,
) -> Result<Option<ProjectScope>, ApiError> {
    if state.shared.is_none() {
        return Ok(None);
    }
    let Some(pool) = state.pg.as_ref() else {
        return Ok(None);
    };
    let principal = match &caller.principal {
        CallerPrincipal::Human(p) => Some(*p.principal_id.as_uuid()),
        _ => None,
    };
    project_scope(
        pool,
        *caller.context.tenant_id.as_uuid(),
        *project.as_uuid(),
        principal,
    )
    .await
    .map(Some)
    .map_err(internal)
}

pub const MASK: &str = "••••••••";

/// Whether the server lets a project point a URL setting at a private
/// address (`KORESTRA_ALLOW_PRIVATE_FETCH`).
pub fn private_addresses_allowed() -> bool {
    matches!(
        env("KORESTRA_ALLOW_PRIVATE_FETCH")
            .as_deref()
            .map(str::trim),
        Some("on" | "1" | "true" | "yes")
    )
}

/// Check one value against its definition. `shared` applies the machine
/// guards: a URL must not point at the server's own network unless the
/// operator allowed it.
pub async fn validate(def: &SettingDef, value: &str, shared: bool) -> Result<String, String> {
    validate_in(def, value, shared, false).await
}

/// [`validate`] for a project whose pages another place may read
/// (`reads_elsewhere`): `KORESTRA_WEB_FETCH=private` then reaches that place's
/// network, not the server's.
pub async fn validate_in(
    def: &SettingDef,
    value: &str,
    shared: bool,
    reads_elsewhere: bool,
) -> Result<String, String> {
    let v = value.trim().to_string();
    match def.kind {
        Kind::Text => {
            if v.chars().count() > 4_000 {
                return Err(format!("{} is too long", def.label));
            }
            // A login's site may not point the server at its own network.
            if shared
                && (def.name == "ATLASSIAN_SITE" || def.name == "MY_ATLASSIAN_SITE")
                && !v.is_empty()
            {
                crate::connectors::check_site(&v).await.map_err(|e| {
                    format!("{}: {}", def.label, e.trim_start_matches("the site: "))
                })?;
            }
        }
        Kind::Switch => {
            let lower = v.to_ascii_lowercase();
            if !matches!(
                lower.as_str(),
                "on" | "off" | "1" | "0" | "true" | "false" | "yes" | "no"
            ) {
                return Err(format!("{} is on or off", def.label));
            }
            return Ok(if matches!(lower.as_str(), "on" | "1" | "true" | "yes") {
                "on".into()
            } else {
                "off".into()
            });
        }
        Kind::Number { min, max } => {
            let n: i64 = v
                .replace(['_', ' '], "")
                .parse()
                .map_err(|_| format!("{} is a whole number", def.label))?;
            if n < min || n > max {
                return Err(format!("{} must be between {min} and {max}", def.label));
            }
            return Ok(n.to_string());
        }
        Kind::Choice(choices) => {
            let lower = v.to_ascii_lowercase();
            if !choices.contains(&lower.as_str()) {
                return Err(format!("{} is one of: {}", def.label, choices.join(", ")));
            }
            if shared
                && def.name == "KORESTRA_WEB_FETCH"
                && lower == "private"
                && !reads_elsewhere
                && !private_addresses_allowed()
            {
                return Err(crate::exec_place::installed()
                    .private_web_refused()
                    .to_string());
            }
            return Ok(lower);
        }
        Kind::Url => {
            let url = reqwest::Url::parse(&v).map_err(|_| format!("{} is not a URL", def.label))?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(format!("{} must be http(s)", def.label));
            }
            if shared && !private_addresses_allowed() {
                crate::web_fetch::check_public_url(&url)
                    .await
                    .map_err(|e| format!("{}: {e}", def.label))?;
            }
        }
    }
    Ok(v)
}

/// Apply changes to a project's settings: `Some(value)` sets, `None` or an
/// empty value removes, the mask keeps a secret as it is.
pub async fn save_project(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    changes: &serde_json::Map<String, Value>,
    actor: Option<Uuid>,
) -> Result<Vec<String>, String> {
    save_project_in(pool, tenant, project, changes, actor, true).await
}

/// Local mode: what a project sets for itself over the environment — its
/// model and agent/chat settings, never a source credential (those are set
/// on Connectors, for the whole install).
pub async fn save_local_project(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    changes: &serde_json::Map<String, Value>,
    actor: Option<Uuid>,
) -> Result<Vec<String>, String> {
    for name in changes.keys() {
        if let Some(d) = def(name).filter(|d| d.scope == Scope::Project) {
            if !local_project_setting(d) {
                return Err(format!(
                    "{} is a connector login: set it on Connectors, where it serves every project",
                    d.label
                ));
            }
        }
    }
    save_project_in(pool, tenant, project, changes, actor, false).await
}

async fn save_project_in(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    changes: &serde_json::Map<String, Value>,
    actor: Option<Uuid>,
    shared: bool,
) -> Result<Vec<String>, String> {
    // Whether another place reads the project's pages: then a private
    // address is that place's network, not this server's.
    let reads_elsewhere = crate::exec_place::installed()
        .elsewhere(
            &crate::exec_place::ExecCtx {
                pool: pool.clone(),
                tenant,
                project,
                person: None,
                shared,
            },
            crate::exec_place::Work::Web,
            &[],
        )
        .await
        .is_some();
    let mut checked: Vec<(&'static SettingDef, Option<String>)> = Vec::new();
    for (name, value) in changes {
        let def = def(name)
            .filter(|d| d.scope == Scope::Project)
            .ok_or_else(|| format!("{name} is not a project setting"))?;
        let text = match value {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) if def.secret && s == MASK => continue,
            Value::String(s) => Some(s.clone()),
            Value::Bool(b) => Some(if *b { "on" } else { "off" }.to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => return Err(format!("{name}: a text value")),
        };
        let text = match text {
            Some(t) => Some(validate_in(def, &t, shared, reads_elsewhere).await?),
            None => None,
        };
        if shared {
            layers().check(def, text.as_deref())?;
        }
        checked.push((def, text));
    }
    let key = if checked.iter().any(|(d, v)| d.secret && v.is_some()) {
        Some(crate::connections::secrets_key(true)?)
    } else {
        None
    };
    let owner = project_owner(project);
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let mut changed = Vec::new();
    for (def, value) in checked {
        let table = if def.secret {
            "project_secrets"
        } else {
            "project_settings"
        };
        match value {
            None => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM {table} WHERE tenant_id = $1 AND project_id = $2 AND name = $3"
                )))
                .bind(tenant)
                .bind(project)
                .bind(def.name)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
            Some(v) if def.secret => {
                let sealed = crate::connections::seal_with(
                    key.as_ref().expect("key loaded for a secret"),
                    tenant,
                    &owner,
                    def.name,
                    &v,
                )?;
                sqlx::query(
                    "INSERT INTO project_secrets
                       (tenant_id, project_id, name, sealed, updated_by, updated_at)
                     VALUES ($1,$2,$3,$4,$5,NOW())
                     ON CONFLICT (tenant_id, project_id, name)
                     DO UPDATE SET sealed = EXCLUDED.sealed, updated_by = EXCLUDED.updated_by,
                                   updated_at = NOW()",
                )
                .bind(tenant)
                .bind(project)
                .bind(def.name)
                .bind(sealed)
                .bind(actor)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
            Some(v) => {
                sqlx::query(
                    "INSERT INTO project_settings
                       (tenant_id, project_id, name, value, updated_by, updated_at)
                     VALUES ($1,$2,$3,$4,$5,NOW())
                     ON CONFLICT (tenant_id, project_id, name)
                     DO UPDATE SET value = EXCLUDED.value, updated_by = EXCLUDED.updated_by,
                                   updated_at = NOW()",
                )
                .bind(tenant)
                .bind(project)
                .bind(def.name)
                .bind(v)
                .bind(actor)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
        }
        changed.push(def.name.to_string());
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    forget(tenant, project);
    crate::connections::invalidate(tenant);
    Ok(changed)
}

/// A scope for reading a project's own logins as the connector code reads
/// them: `values` are the project's, with the connectors to read switched on.
pub fn login_scope(
    tenant: Uuid,
    project: Uuid,
    values: HashMap<String, String>,
    pool: PgPool,
) -> ProjectScope {
    ProjectScope::from_source(
        tenant,
        Some(project),
        None,
        Some(pool.clone()),
        Arc::new(TeamProject {
            tenant,
            project: Some(project),
            values: Arc::new(values),
            from_org: Arc::new(HashSet::new()),
            pool: Some(pool),
        }),
    )
}

/// Store one project login value by its stored name: sealed when the
/// catalog says it is a secret, plain otherwise; `None` removes it.
pub async fn put_project_secret_or_value(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    name: &str,
    value: Option<&str>,
    actor: Option<Uuid>,
) -> Result<(), String> {
    let secret = def(name).is_none_or(|d| d.secret);
    if secret {
        return put_project_secret(pool, tenant, project, name, value).await;
    }
    match value {
        Some(v) => {
            sqlx::query(
                "INSERT INTO project_settings
                   (tenant_id, project_id, name, value, updated_by, updated_at)
                 VALUES ($1,$2,$3,$4,$5,NOW())
                 ON CONFLICT (tenant_id, project_id, name)
                 DO UPDATE SET value = EXCLUDED.value, updated_by = EXCLUDED.updated_by,
                               updated_at = NOW()",
            )
            .bind(tenant)
            .bind(project)
            .bind(name)
            .bind(v)
            .bind(actor)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        None => {
            sqlx::query(
                "DELETE FROM project_settings WHERE tenant_id = $1 AND project_id = $2 AND name = $3",
            )
            .bind(tenant)
            .bind(project)
            .bind(name)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
    }
    forget(tenant, project);
    crate::connections::invalidate(tenant);
    Ok(())
}

/// Store (`Some`) or remove (`None`) one sealed project value by name,
/// unchecked: a sign-in's tokens, written by Korestra itself.
pub async fn put_project_secret(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    name: &str,
    value: Option<&str>,
) -> Result<(), String> {
    match value {
        Some(v) => {
            let sealed = crate::connections::seal_with(
                &crate::connections::secrets_key(true)?,
                tenant,
                &project_owner(project),
                name,
                v,
            )?;
            sqlx::query(
                "INSERT INTO project_secrets (tenant_id, project_id, name, sealed, updated_at)
                 VALUES ($1,$2,$3,$4,NOW())
                 ON CONFLICT (tenant_id, project_id, name)
                 DO UPDATE SET sealed = EXCLUDED.sealed, updated_at = NOW()",
            )
            .bind(tenant)
            .bind(project)
            .bind(name)
            .bind(sealed)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        None => {
            sqlx::query(
                "DELETE FROM project_secrets WHERE tenant_id = $1 AND project_id = $2 AND name = $3",
            )
            .bind(tenant)
            .bind(project)
            .bind(name)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
    }
    forget(tenant, project);
    crate::connections::invalidate(tenant);
    Ok(())
}

// ---------------------------------------------------------------------------
// The organization's model (shared mode)
// ---------------------------------------------------------------------------

/// What an organization may set: whether projects inherit its model, and
/// the model.
pub fn org_defs() -> impl Iterator<Item = &'static SettingDef> {
    def(ORG_MODEL_INHERIT)
        .into_iter()
        .chain(all_defs().filter(|d| d.scope == Scope::Project && MODEL_LAYER.contains(&d.name)))
}

fn org_def(name: &str) -> Option<&'static SettingDef> {
    org_defs().find(|d| d.name == name)
}

const ORG_OWNER: &str = "organization";

type OrgLoaded = (Instant, Arc<HashMap<String, String>>);
static ORG_CACHE: OnceLock<Mutex<HashMap<Uuid, OrgLoaded>>> = OnceLock::new();

fn org_cache() -> &'static Mutex<HashMap<Uuid, OrgLoaded>> {
    ORG_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// An organization's stored values, secrets opened (one that does not open
/// is left out).
pub async fn load_org(pool: &PgPool, tenant: Uuid) -> Result<HashMap<String, String>, String> {
    if let Ok(c) = org_cache().lock() {
        if let Some((at, values)) = c.get(&tenant) {
            if at.elapsed() < CACHE_FOR {
                return Ok((**values).clone());
            }
        }
    }
    let rows: Vec<(String, Option<String>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT name, value, sealed FROM organization_settings WHERE tenant_id = $1",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut out = HashMap::new();
    let mut key = None;
    for (name, value, sealed) in rows {
        match (value, sealed) {
            (Some(v), _) => {
                out.insert(name, v);
            }
            (None, Some(bytes)) => {
                if key.is_none() {
                    key = crate::connections::secrets_key(false).ok();
                }
                if let Some(v) = key.as_ref().and_then(|k| {
                    crate::connections::open_with(k, tenant, ORG_OWNER, &name, &bytes)
                }) {
                    out.insert(name, v);
                }
            }
            _ => {}
        }
    }
    if let Ok(mut c) = org_cache().lock() {
        c.insert(tenant, (Instant::now(), Arc::new(out.clone())));
    }
    Ok(out)
}

/// Apply changes to an organization's model: `Some(value)` sets, `None` or
/// an empty value removes, the mask keeps a secret.
/// Set (or, `None`, clear) one plain organization setting that is not part
/// of its model (`KORESTRA_SLACK_READ_FROM`); the caller has checked the value.
pub async fn save_org_value(
    pool: &PgPool,
    tenant: Uuid,
    name: &str,
    value: Option<&str>,
    actor: Option<Uuid>,
) -> Result<(), String> {
    match value {
        None => {
            sqlx::query("DELETE FROM organization_settings WHERE tenant_id = $1 AND name = $2")
                .bind(tenant)
                .bind(name)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
        }
        Some(v) => {
            sqlx::query(
                "INSERT INTO organization_settings (tenant_id, name, value, sealed, updated_by, updated_at)
                 VALUES ($1, $2, $3, NULL, $4, NOW())
                 ON CONFLICT (tenant_id, name) DO UPDATE SET value = EXCLUDED.value,
                     sealed = NULL, updated_by = EXCLUDED.updated_by, updated_at = NOW()",
            )
            .bind(tenant)
            .bind(name)
            .bind(v)
            .bind(actor)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
    }
    if let Ok(mut c) = org_cache().lock() {
        c.remove(&tenant);
    }
    Ok(())
}

pub async fn save_org(
    pool: &PgPool,
    tenant: Uuid,
    changes: &serde_json::Map<String, Value>,
    actor: Option<Uuid>,
) -> Result<Vec<String>, String> {
    let mut checked: Vec<(&'static SettingDef, Option<String>)> = Vec::new();
    for (name, value) in changes {
        let def = org_def(name)
            .ok_or_else(|| format!("{name} is not one of the organization's model settings"))?;
        let text = match value {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) if def.secret && s == MASK => continue,
            Value::String(s) => Some(s.clone()),
            Value::Bool(b) => Some(if *b { "on" } else { "off" }.to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => return Err(format!("{name}: a text value")),
        };
        let text = match text {
            Some(t) => Some(validate(def, &t, true).await?),
            None => None,
        };
        layers().check(def, text.as_deref())?;
        checked.push((def, text));
    }
    let key = if checked.iter().any(|(d, v)| d.secret && v.is_some()) {
        Some(crate::connections::secrets_key(true)?)
    } else {
        None
    };
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let mut changed = Vec::new();
    for (def, value) in checked {
        let (plain, sealed) = match value {
            None => {
                sqlx::query("DELETE FROM organization_settings WHERE tenant_id = $1 AND name = $2")
                    .bind(tenant)
                    .bind(def.name)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
                changed.push(def.name.to_string());
                continue;
            }
            Some(v) if def.secret => (
                None,
                Some(crate::connections::seal_with(
                    key.as_ref().expect("key loaded for a secret"),
                    tenant,
                    ORG_OWNER,
                    def.name,
                    &v,
                )?),
            ),
            Some(v) => (Some(v), None),
        };
        sqlx::query(
            "INSERT INTO organization_settings (tenant_id, name, value, sealed, updated_by, updated_at)
             VALUES ($1,$2,$3,$4,$5,NOW())
             ON CONFLICT (tenant_id, name) DO UPDATE SET value = EXCLUDED.value,
                 sealed = EXCLUDED.sealed, updated_by = EXCLUDED.updated_by, updated_at = NOW()",
        )
        .bind(tenant)
        .bind(def.name)
        .bind(plain)
        .bind(sealed)
        .bind(actor)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        changed.push(def.name.to_string());
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    if let Ok(mut c) = org_cache().lock() {
        c.remove(&tenant);
    }
    if let Ok(mut c) = cache().lock() {
        c.retain(|(t, _), _| *t != tenant);
    }
    crate::connections::invalidate(tenant);
    Ok(changed)
}

/// The organization's model as the Organization page shows it: every name
/// with whether it is set, plain values to who may change them, secrets as
/// the mask; members see only whether a model is set and whether projects
/// use it.
pub async fn org_model_view(pool: &PgPool, tenant: Uuid, manage: bool) -> Result<Value, String> {
    let rows: Vec<(String, Option<String>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT name, value, sealed FROM organization_settings WHERE tenant_id = $1",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let stored: HashMap<String, (Option<String>, bool)> = rows
        .into_iter()
        .map(|(n, v, s)| (n, (v, s.is_some())))
        .collect();
    let opened = load_org(pool, tenant).await?;
    let inherited = opened.get(ORG_MODEL_INHERIT).map(String::as_str) != Some("off");
    let has_model = defines_endpoint(&opened);
    let mut out = json!({
        "editable": manage,
        "has_model": has_model,
        "inherited": inherited,
    });
    if manage {
        let settings: Vec<Value> = org_defs()
            .map(|d| {
                let mut v = describe_def(d);
                v["help"] = json!(screen_help(d, true));
                let (set, value, unreadable) = match stored.get(d.name) {
                    Some((_, true)) => (
                        true,
                        Value::from(MASK),
                        !opened.contains_key(d.name),
                    ),
                    Some((Some(val), false)) => (true, Value::from(val.clone()), false),
                    _ => (false, Value::Null, false),
                };
                v["set"] = json!(set);
                v["value"] = value;
                if unreadable {
                    v["problem"] = json!(
                        "stored, but it cannot be opened with this server's secrets key — set it again"
                    );
                }
                v
            })
            .collect();
        out["settings"] = json!(settings);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

fn internal(e: impl std::fmt::Display) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "internal", "detail": e.to_string()})),
    )
}

fn bad_request(msg: impl Into<String>) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "invalid_setting", "detail": msg.into()})),
    )
}

fn kind_json(kind: Kind) -> Value {
    match kind {
        Kind::Text => json!({"type": "text"}),
        Kind::Url => json!({"type": "url"}),
        Kind::Number { min, max } => json!({"type": "number", "min": min, "max": max}),
        Kind::Choice(c) => json!({"type": "choice", "choices": c}),
        Kind::Switch => json!({"type": "switch"}),
    }
}

/// A setting's definition as the screens show it.
pub fn describe_def(d: &SettingDef) -> Value {
    json!({
        "name": d.name,
        "scope": d.scope.as_str(),
        "secret": d.secret,
        "kind": kind_json(d.kind),
        "group": d.group,
        "label": d.label,
        "help": d.help,
    })
}

/// May this caller change the project's settings? The project admin only:
/// the credentials are the project admin's to provide, not the organization
/// admins'.
async fn require_project_admin(
    state: &AppState,
    caller: &Caller,
    project: ProjectId,
) -> Result<(), ApiError> {
    state
        .authorize(caller, Some(project), Action::ManageProjectSettings)
        .await
}

/// `GET /api/v1/projects/{id}/settings` — the catalog with this project's
/// values (secrets as the mask). Local mode: the model and agent/chat
/// settings the project may set over the environment, each with what it
/// falls back to (`inherited`); connector logins are on Connectors.
pub async fn get_project_settings(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let project = ProjectId::from_uuid(id);
    // The project admin's: a member sees none of a project's configuration.
    require_project_admin(&state, &caller, project).await?;
    let shared = state.shared.is_some();
    let editable = state.pg.is_some();
    let (plain, secrets) = match state.pg.as_ref() {
        Some(pool) => stored_project_names(pool, *caller.context.tenant_id.as_uuid(), id)
            .await
            .map_err(internal)?,
        None => (HashMap::new(), HashMap::new()),
    };
    // What answers each setting for this project now: the layer it comes from.
    let source = match state.pg.as_ref() {
        Some(pool) => project_model_scope(pool, *caller.context.tenant_id.as_uuid(), id, shared)
            .await
            .ok()
            .flatten()
            .map(|s| s.source().clone()),
        None => None,
    };
    let settings: Vec<Value> = project_defs()
        .filter(|d| shared || local_project_setting(d))
        // Connectors and their logins have screens of their own.
        .filter(|d| d.group != GROUP_SOURCES && d.group != GROUP_CONNECTORS)
        .filter(|d| shown_on_screen(d, shared))
        .map(|d| {
            let mut v = describe_def(d);
            v["help"] = json!(screen_help(d, shared));
            let (set, value, unreadable) = if d.secret {
                match secrets.get(d.name) {
                    Some(opens) => (true, Value::from(MASK), !opens),
                    None => (false, Value::Null, false),
                }
            } else {
                match plain.get(d.name) {
                    Some(val) => (true, Value::from(val.clone()), false),
                    None => (false, Value::Null, false),
                }
            };
            v["set"] = json!(set);
            v["value"] = value;
            v["from"] = json!(source
                .as_ref()
                .and_then(|s| s.layer(d.name, d.scope))
                .map(Layer::as_str));
            if unreadable {
                v["problem"] = json!(
                    "stored, but it cannot be opened with this server's secrets key — set it again"
                );
            }
            v
        })
        .collect();
    let effective = match state.pg.as_ref() {
        Some(pool) => {
            project_model_effective(pool, *caller.context.tenant_id.as_uuid(), id, shared).await
        }
        None => json!({"configured": false, "from": "none"}),
    };
    Ok(Json(json!({
        "project_id": id,
        // Whose values these are: a team's project, or a project without
        // sign-in (its owner's).
        "source": if shared { "project" } else { "local_project" },
        "editable": editable,
        "settings": settings,
        "effective": effective,
    })))
}

/// A setting's help as a screen of this mode shows it: the catalog's help
/// names both modes' defaults; a screen says only its own.
pub fn screen_help(def: &SettingDef, shared: bool) -> &'static str {
    if let Some(help) = layers().screen_help(def, shared) {
        return help;
    }
    let pick =
        |local: &'static str, shared_text: &'static str| if shared { shared_text } else { local };
    match def.name {
        "KORESTRA_LOCAL_MODEL_URL" => pick(
            def.help,
            "When set, this project — chat and background runs — sends prompts only here, never to \
             a cloud endpoint. Example: https://models.example.com/v1. An address on the server's \
             own network (localhost, 10.…, 192.168.…) is reached only when the server's operator \
             allows it (KORESTRA_ALLOW_PRIVATE_FETCH=on).",
        ),
        "LLM_CACHE_TTL" => pick(
            "How long the project agent's runs and other work for the project stay cached, where \
             the model offers a choice (Claude 4.5 onward). Default 1h; 5m writes cost less but \
             expire sooner. Your chats and custom-agent runs stay cached for an hour.",
            def.help,
        ),
        "KORESTRA_AUTO_APPROVE" => pick(
            "On unless set off. Off: every statement waits for approval in the Inbox.",
            "Off unless set on. Off: every statement waits for approval in the Inbox.",
        ),
        "KORESTRA_REMOTE_EGRESS" => pick(
            "confidential (the default here): Slack direct messages, group DMs, private channels and \
             Google Chat direct messages and group chats may be sent to the model. internal: they are \
             withheld.",
            "internal (the default): Slack direct messages, group DMs, private channels and Google \
             Chat direct messages and group chats are withheld. confidential: they are sent.",
        ),
        "KORESTRA_WEB_FETCH" => pick(
            "Chat and the agent read public web pages and API answers (on unless set off). private \
             also reaches private addresses: this machine's.",
            "Chat and the agent read public web pages and API answers (off unless set on). private \
             also reaches private addresses: the server's, when its operator allows it.",
        ),
        "KORESTRA_WEB_SEARCH" => pick(
            "on | off | a search tool type the endpoint offers (on unless set off). Sends the \
             model's query to the provider's search engine.",
            "on | off | a search tool type the endpoint offers (off unless set on). Sends the \
             model's query to the provider's search engine.",
        ),
        _ => def.help,
    }
}

/// Settings the screens leave out: an older alias (still read), and in
/// shared mode what belongs to the machine Korestra runs on.
/// The API still takes them.
pub fn shown_on_screen(def: &SettingDef, shared: bool) -> bool {
    match def.name {
        "KORESTRA_AUTO_DISTILL" => false,
        "KORESTRA_NOTIFY" => !shared,
        _ => true,
    }
}

/// The scope a project's own model is read in: the project's values (and the
/// organization's model it inherits) in shared mode, the project's own in
/// local mode. No person's.
pub async fn project_model_scope(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    shared: bool,
) -> Result<Option<ProjectScope>, String> {
    if shared {
        project_scope(pool, tenant, project, None).await.map(Some)
    } else {
        Ok(local_scope(pool, tenant, project).await)
    }
}

/// Where a project's model comes from now, its provider and models, or why
/// none can be used. Never a key.
pub async fn project_model_effective(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    shared: bool,
) -> Value {
    let scope = match project_model_scope(pool, tenant, project, shared).await {
        Ok(s) => s,
        Err(e) => return json!({"configured": false, "from": "none", "problem": e}),
    };
    let source = scope.as_ref().map(|s| s.model_source());
    let mut out = maybe_scoped(scope, async { crate::llm::model_summary() }).await;
    let configured = out["configured"].as_bool().unwrap_or(false);
    out["from"] = json!(match (configured, shared, source) {
        (false, _, _) => "none",
        (true, true, Some("organization")) => "organization",
        (true, _, _) => "project",
    });
    out
}

/// `PUT /api/v1/projects/{id}/settings` `{"settings": {"NAME": "value" | null}}`.
pub async fn put_project_settings(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let project = ProjectId::from_uuid(id);
    require_project_admin(&state, &caller, project).await?;
    let pool = state
        .pg
        .as_ref()
        .ok_or_else(|| internal("no ledger database"))?;
    let changes = body
        .get("settings")
        .and_then(Value::as_object)
        .ok_or_else(|| bad_request("expected {\"settings\": {NAME: value}}"))?;
    let actor = match &caller.principal {
        CallerPrincipal::Human(p) => Some(*p.principal_id.as_uuid()),
        _ => None,
    };
    let tenant = *caller.context.tenant_id.as_uuid();
    let changed = if state.shared.is_some() {
        save_project(pool, tenant, id, changes, actor).await
    } else {
        save_local_project(pool, tenant, id, changes, actor).await
    }
    .map_err(bad_request)?;
    crate::rag::invalidate_cache(tenant, id);
    Ok(Json(json!({"changed": changed})))
}
