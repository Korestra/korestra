// SPDX-License-Identifier: Apache-2.0
//! The tool surface exposed over MCP.
//!
//! No tool here mutates project memory, approves or publishes statements,
//! edits settings, or writes to external systems. Every call proxies through
//! the authenticated Korestra server, which enforces caller authorization,
//! source scope, and credential resolution.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

/// Every exposed tool is read-only with respect to project memory and sources.
/// There is deliberately no memory-mutating variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    ReadOnly,
}

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub kind: ToolKind,
}

/// The complete MCP tool set.
pub fn read_only_tools() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "korestra_health",
            description: concat!(
                "Report the ",
                korestra_domain::product!(),
                " server health and authentication status. Read-only."
            ),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_collection_health",
            description: "Read collection health and per-source digest (stored-record counts and source status). Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_list_projects",
            description: concat!(
                "List projects accessible to the authenticated caller in ",
                korestra_domain::product!(),
                ". Call this first to obtain a project_id. Read-only."
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "include_archived": { "type": "boolean", "description": "Include archived projects" }
                },
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_project_brief",
            description: "Read the project brief: recent activity summary, open loops, and items waiting for attention. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" }
                },
                "required": ["project_id"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_list_uploads",
            description: "List evidence upload receipts for a project. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" }
                },
                "required": ["project_id"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_repo_map",
            description: "Read the project's repository map snapshot as authorized by the server (paths, commit SHA, and gaps). Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" }
                },
                "required": ["project_id"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_memory",
            description: "Read the project's memory document (MEMORY.md): a topic summary of approved project knowledge in which every line cites the claims it rests on [C:id]. Start here to understand a project. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" }
                },
                "required": ["project_id"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_search_memory",
            description: "Search ONLY project memory claims (hybrid lexical + semantic when enabled) inside one authorized project scope. Does not search raw source references or call an LLM. Returns claims with review and lifecycle labels. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "query": { "type": "string", "description": "Search query text" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum claims to return (default 20)" },
                    "include_pending": { "type": "boolean", "description": "Also include pending claims (always labeled pending)" }
                },
                "required": ["project_id", "query"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_memory_ask",
            description: "Fast extractive Q&A over ONLY project memory claims (no LLM synthesis, no live sources). Every sentence carries citations and support labels; abstention is explicit. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "question": { "type": "string", "description": "Question text" },
                    "include_pending": { "type": "boolean", "description": "Include pending claims (always labeled pending)" }
                },
                "required": ["project_id", "question"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_search_references",
            description: "Search ONLY the project's indexed source references (collected content chunks and change history from GitHub, Jira, Confluence, Slack, Google Drive/Chat, uploads, and web). Does not search memory claims or call a chat model. Enforces caller source scope. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "query": { "type": "string", "description": "Search query text" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum reference hits to return (default 15)" },
                    "provider": {
                        "type": "string",
                        "description": "Optional provider filter: github, jira, confluence, slack, google_drive, google_chat, upload, web"
                    },
                    "entry_kind": {
                        "type": "string",
                        "enum": ["content", "history"],
                        "description": "Optional filter: 'content' for item text chunks or 'history' for recorded changes"
                    }
                },
                "required": ["project_id", "query"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_claim_history",
            description: "Why / what-changed timeline for one memory claim: append-only history with review, lifecycle, effective and known times. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "claim_id": { "type": "string", "description": "Claim UUID" }
                },
                "required": ["project_id", "claim_id"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_context",
            description: "Compile the bounded coding context for a task at an explicit checkout (branch and commit). Critical constraints are never silently truncated; readiness names relevant blockers. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "task": { "type": "string", "description": "Task description" },
                    "branch": { "type": "string", "description": "Checkout branch (validated)" },
                    "commit": { "type": "string", "description": "Checkout commit (validated)" },
                    "component": { "type": "string", "description": "Optional component scope" },
                    "budget_chars": { "type": "integer", "minimum": 1, "maximum": 100000 },
                    "open_issues": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["project_id", "task", "branch", "commit"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_ask",
            description: "Ask the project's conversational assistant a question (searches memory, references, and live connected sources using the server's authorized credentials). Waits for the answer by default (set wait=false to return a session_id immediately and follow with korestra_watch_session). Pass session_id to continue an existing conversation.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "question": { "type": "string", "description": "Question or prompt for the project assistant" },
                    "session_id": { "type": "string", "description": "Optional existing chat session UUID to continue" },
                    "wait": { "type": "boolean", "description": "Wait for the answer before returning (default true). Set false to start async and poll with korestra_watch_session." },
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 600, "description": "Maximum seconds to wait when wait=true (default 120)" },
                    "include_sources": { "type": "boolean", "description": "Allow searching references and live sources (default true)" },
                    "include_pending": { "type": "boolean", "description": "Include pending memory claims (default false)" },
                    "model": { "type": "string", "description": "Optional model override from the project's available models" },
                    "effort": { "type": "string", "description": "Optional reasoning effort override (low, medium, high)" }
                },
                "required": ["project_id", "question"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_watch_session",
            description: "Watch or fetch the status, progress steps, pending clarifying questions, and final answer of a chat session or custom agent run. Waits until completion or timeout when wait=true.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "session_id": { "type": "string", "description": "Chat or custom agent run session UUID" },
                    "wait": { "type": "boolean", "description": "Wait for completion up to timeout_seconds (default true). Set false for an immediate snapshot." },
                    "timeout_seconds": { "type": "integer", "minimum": 0, "maximum": 600, "description": "Maximum seconds to wait when wait=true (default 120)" }
                },
                "required": ["project_id", "session_id"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_answer_question",
            description: "Reply to a clarifying question posed by a running chat or custom agent session, optionally waiting for the final answer.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "session_id": { "type": "string", "description": "Session UUID" },
                    "question_id": { "type": "string", "description": "Pending question ID returned by korestra_ask, korestra_run_agent, or korestra_watch_session" },
                    "answer": { "type": "string", "description": "Answer text for the pending question" },
                    "wait": { "type": "boolean", "description": "Wait for the session to finish after answering (default true)" },
                    "timeout_seconds": { "type": "integer", "minimum": 0, "maximum": 600, "description": "Maximum seconds to wait when wait=true (default 120)" }
                },
                "required": ["project_id", "session_id", "question_id", "answer"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_list_chats",
            description: "List recent chat sessions for a project. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum chats to return (default 20)" }
                },
                "required": ["project_id"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_list_agents",
            description: "List custom agents configured on a project (id, name, description, tags, readiness, and missing variables). Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" }
                },
                "required": ["project_id"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_run_agent",
            description: "Run a project's custom agent (by UUID or exact agent name) with a prompt, using the server's authorized credentials and agent configuration. Waits for the answer by default (set wait=false to return session_id immediately and follow with korestra_watch_session).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "agent": { "type": "string", "description": "Custom agent UUID or exact agent name (from korestra_list_agents)" },
                    "message": { "type": "string", "description": "Task or prompt for the custom agent" },
                    "wait": { "type": "boolean", "description": "Wait for the run to finish before returning (default true). Set false to return session_id immediately." },
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 600, "description": "Maximum seconds to wait when wait=true (default 180)" },
                    "model": { "type": "string", "description": "Optional model override" },
                    "effort": { "type": "string", "description": "Optional reasoning effort override (low, medium, high)" }
                },
                "required": ["project_id", "agent", "message"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
        ToolSpec {
            name: "korestra_list_agent_runs",
            description: "List recent runs of a custom agent (identified by UUID or exact name), including session IDs and completion status. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project UUID" },
                    "agent": { "type": "string", "description": "Custom agent UUID or exact agent name" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum runs to return (default 20)" }
                },
                "required": ["project_id", "agent"],
                "additionalProperties": false
            }),
            kind: ToolKind::ReadOnly,
        },
    ]
}

pub struct ToolRegistry {
    tools: Vec<ToolSpec>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: read_only_tools(),
        }
    }

    pub fn get(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.iter().find(|t| t.name == name)
    }

    /// MCP `tools/list` payload.
    pub fn list(&self) -> Value {
        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": t.input_schema,
                })
            })
            .collect();
        json!({ "tools": tools })
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.tools.iter().map(|t| t.name).collect()
    }

    pub fn all_read_only(&self) -> bool {
        self.tools.iter().all(|t| t.kind == ToolKind::ReadOnly)
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct ListProjectsArgs {
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Debug, Deserialize)]
pub struct ProjectIdArgs {
    pub project_id: String,
}

#[derive(Debug, Deserialize)]
pub struct SearchMemoryArgs {
    pub project_id: String,
    pub query: String,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub include_pending: bool,
}

#[derive(Debug, Deserialize)]
pub struct MemoryAskArgs {
    pub project_id: String,
    pub question: String,
    #[serde(default)]
    pub include_pending: bool,
}

#[derive(Debug, Deserialize)]
pub struct SearchReferencesArgs {
    pub project_id: String,
    pub query: String,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub entry_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ClaimHistoryArgs {
    pub project_id: String,
    pub claim_id: String,
}

#[derive(Debug, Deserialize)]
pub struct ContextArgs {
    pub project_id: String,
    pub task: String,
    pub branch: String,
    pub commit: String,
    #[serde(default)]
    pub component: Option<String>,
    #[serde(default = "default_budget")]
    pub budget_chars: u32,
    #[serde(default)]
    pub open_issues: Vec<String>,
}

fn default_budget() -> u32 {
    8000
}

fn default_true() -> bool {
    true
}

fn default_ask_timeout() -> u64 {
    120
}

fn default_agent_timeout() -> u64 {
    180
}

#[derive(Debug, Deserialize)]
pub struct AskArgs {
    pub project_id: String,
    pub question: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default = "default_true")]
    pub wait: bool,
    #[serde(default = "default_ask_timeout")]
    pub timeout_seconds: u64,
    #[serde(default = "default_true")]
    pub include_sources: bool,
    #[serde(default)]
    pub include_pending: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WatchSessionArgs {
    pub project_id: String,
    pub session_id: String,
    #[serde(default = "default_true")]
    pub wait: bool,
    #[serde(default = "default_ask_timeout")]
    pub timeout_seconds: u64,
}

#[derive(Debug, Deserialize)]
pub struct AnswerQuestionArgs {
    pub project_id: String,
    pub session_id: String,
    pub question_id: String,
    pub answer: String,
    #[serde(default = "default_true")]
    pub wait: bool,
    #[serde(default = "default_ask_timeout")]
    pub timeout_seconds: u64,
}

#[derive(Debug, Deserialize)]
pub struct ListChatsArgs {
    pub project_id: String,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct RunAgentArgs {
    pub project_id: String,
    pub agent: String,
    pub message: String,
    #[serde(default = "default_true")]
    pub wait: bool,
    #[serde(default = "default_agent_timeout")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ListAgentRunsArgs {
    pub project_id: String,
    pub agent: String,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Backing implementation for the tools.
#[async_trait]
pub trait ToolProvider: Send + Sync {
    async fn korestra_health(&self) -> Result<Value, String>;
    async fn korestra_collection_health(&self) -> Result<Value, String>;
    async fn korestra_list_projects(&self, args: ListProjectsArgs) -> Result<Value, String>;
    async fn korestra_project_brief(&self, args: ProjectIdArgs) -> Result<Value, String>;
    async fn korestra_list_uploads(&self, args: ProjectIdArgs) -> Result<Value, String>;
    async fn korestra_repo_map(&self, args: ProjectIdArgs) -> Result<Value, String>;
    async fn korestra_memory(&self, args: ProjectIdArgs) -> Result<Value, String>;
    async fn korestra_search_memory(&self, args: SearchMemoryArgs) -> Result<Value, String>;
    async fn korestra_memory_ask(&self, args: MemoryAskArgs) -> Result<Value, String>;
    async fn korestra_search_references(&self, args: SearchReferencesArgs)
        -> Result<Value, String>;
    async fn korestra_claim_history(&self, args: ClaimHistoryArgs) -> Result<Value, String>;
    async fn korestra_context(&self, args: ContextArgs) -> Result<Value, String>;
    async fn korestra_ask(&self, args: AskArgs) -> Result<Value, String>;
    async fn korestra_watch_session(&self, args: WatchSessionArgs) -> Result<Value, String>;
    async fn korestra_answer_question(&self, args: AnswerQuestionArgs) -> Result<Value, String>;
    async fn korestra_list_chats(&self, args: ListChatsArgs) -> Result<Value, String>;
    async fn korestra_list_agents(&self, args: ProjectIdArgs) -> Result<Value, String>;
    async fn korestra_run_agent(&self, args: RunAgentArgs) -> Result<Value, String>;
    async fn korestra_list_agent_runs(&self, args: ListAgentRunsArgs) -> Result<Value, String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_set_is_exactly_the_declared_contract() {
        let reg = ToolRegistry::new();
        let mut names = reg.names();
        names.sort_unstable();
        assert_eq!(
            names,
            vec![
                "korestra_answer_question",
                "korestra_ask",
                "korestra_claim_history",
                "korestra_collection_health",
                "korestra_context",
                "korestra_health",
                "korestra_list_agent_runs",
                "korestra_list_agents",
                "korestra_list_chats",
                "korestra_list_projects",
                "korestra_list_uploads",
                "korestra_memory",
                "korestra_memory_ask",
                "korestra_project_brief",
                "korestra_repo_map",
                "korestra_run_agent",
                "korestra_search_memory",
                "korestra_search_references",
                "korestra_watch_session",
            ],
            "the exposed tool set must change only intentionally"
        );
        assert!(reg.all_read_only());
    }

    #[test]
    fn every_tool_has_a_valid_json_schema_object() {
        for spec in read_only_tools() {
            assert_eq!(
                spec.input_schema["type"], "object",
                "{} must declare an object schema",
                spec.name
            );
            assert!(!spec.description.is_empty());
        }
    }

    #[test]
    fn tools_list_payload_has_no_write_semantics() {
        let reg = ToolRegistry::new();
        let listed = serde_json::to_string(&reg.list()).unwrap().to_lowercase();
        let exempt = ["approved", "unapproved"];
        for forbidden in [
            "delete", "write", "update", "approve", "publish", "create", "edit",
        ] {
            let implies = listed
                .split(|c: char| !c.is_ascii_alphabetic())
                .any(|word| {
                    word == forbidden
                        || (!exempt.contains(&word)
                            && (word == format!("{forbidden}s")
                                || word == format!("{forbidden}d")
                                || word == format!("{forbidden}ing")))
                });
            assert!(
                !implies,
                "tool surface must not imply '{}' capability",
                forbidden
            );
        }
        for name in reg.names() {
            let n = name.to_lowercase();
            for forbidden in ["delete", "write", "update", "approve", "publish", "edit"] {
                assert!(
                    !n.contains(forbidden),
                    "tool name {name} must not contain '{forbidden}'"
                );
            }
        }
    }
}
