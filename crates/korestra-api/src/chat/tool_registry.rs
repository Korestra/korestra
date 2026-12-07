// SPDX-License-Identifier: Apache-2.0
//! Trait-backed tool registry for conversational and custom-agent turns.
//!
//! Each tool category implements [`Tool`] and registers into [`ToolRegistry`],
//! keeping dispatch modular while preserving the exact tool switches,
//! exclusion guards, and output contracts of [`Agent::run`].

use async_trait::async_trait;
use korestra_model::ToolCall;
use serde_json::Value;

use super::{provider_of, safe_file_name, truncate_chars, Agent, Args, ChatError, NOT_OFFERED};

pub(super) type DispatchResult = Result<(String, Result<(String, Value), String>), ChatError>;

/// One logical tool (or cohesive family of tools) runnable by [`Agent`].
#[async_trait]
pub(super) trait Tool: Send + Sync {
    /// Whether this tool handles `tool_name` given `agent`'s active switches
    /// and capabilities.
    fn matches(&self, agent: &Agent<'_, '_>, tool_name: &str) -> bool;

    /// Execute the tool call and return `(step_detail, outcome_or_error)`.
    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult;
}

/// Ordered registry of [`Tool`] handlers for [`Agent::run`].
pub(super) struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    /// Default chat & custom-agent tool registry.
    pub(super) fn default_chat() -> Self {
        Self {
            tools: vec![
                Box::new(SearchMemoryTool),
                Box::new(StoredSourcesTool),
                Box::new(LiveConnectorTool),
                Box::new(WebFetchTool),
                Box::new(McpTool),
                Box::new(ProjectOverviewTool),
                Box::new(SourceFileTool),
                Box::new(AttachmentTool),
                Box::new(CreateFileTool),
                Box::new(FeedbackTool),
                Box::new(AskQuestionTool),
                Box::new(MemoryProposalTool),
                Box::new(WritebackProposalTool),
                Box::new(AgentManagementTool),
                Box::new(RunCommandTool),
            ],
        }
    }

    /// Dispatch a tool call through the first matching registered [`Tool`].
    pub(super) async fn dispatch(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        for tool in &self.tools {
            if tool.matches(agent, call.tool.as_str()) {
                return tool.execute(agent, call, args).await;
            }
        }
        Ok((String::new(), Err(format!("{:?} {NOT_OFFERED}", call.tool))))
    }
}

struct SearchMemoryTool;

#[async_trait]
impl Tool for SearchMemoryTool {
    fn matches(&self, _agent: &Agent<'_, '_>, tool: &str) -> bool {
        tool == "search_memory"
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        _call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        let q = args.main("query");
        let limit = args.number("limit");
        let res = agent.search_memory(&q, limit).await?;
        Ok((q, res))
    }
}

struct StoredSourcesTool;

#[async_trait]
impl Tool for StoredSourcesTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        agent.sources_on() && matches!(tool, "search_sources" | "read_source")
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        match call.tool.as_str() {
            "search_sources" => {
                let q = args.main("query");
                let limit = args.number("limit");
                let res = agent.search_sources(&q, limit).await?;
                Ok((q, res))
            }
            _ => {
                let id = args.main("id");
                let res = agent.read_source(&id).await?;
                Ok((id, res))
            }
        }
    }
}

struct LiveConnectorTool;

#[async_trait]
impl Tool for LiveConnectorTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        provider_of(tool).is_some_and(|p| agent.live_for(p).is_some())
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        let detail = [
            "path", "key", "id", "query", "filter", "channel", "repo", "space", "thread",
        ]
        .iter()
        .map(|k| args.main(k))
        .find(|v| !v.is_empty())
        .unwrap_or_default();
        let res = agent.run_live(call, args).await?;
        Ok((detail, res))
    }
}

struct WebFetchTool;

#[async_trait]
impl Tool for WebFetchTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        tool == "web_fetch" && agent.web_on()
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        _args: &Args<'_>,
    ) -> DispatchResult {
        Ok((
            crate::web_fetch::urls_of(&call.args).join(", "),
            agent.web_fetch(&call.args).await,
        ))
    }
}

struct McpTool;

#[async_trait]
impl Tool for McpTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        agent.mcp_on()
            && (matches!(tool, "mcp_search_tools" | "mcp_call_tool") || tool.starts_with("mcp__"))
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        match call.tool.as_str() {
            "mcp_search_tools" => Ok((
                truncate_chars(&args.get("query"), 120),
                agent.mcp_search_tools(&call.args),
            )),
            "mcp_call_tool" => Ok((
                truncate_chars(&args.get("tool"), 120),
                agent.mcp_call_tool(&call.args).await,
            )),
            _ => Ok((
                truncate_chars(&call.args.to_string(), 120),
                agent.mcp_call(call).await,
            )),
        }
    }
}

struct ProjectOverviewTool;

#[async_trait]
impl Tool for ProjectOverviewTool {
    fn matches(&self, _agent: &Agent<'_, '_>, tool: &str) -> bool {
        tool == "project_overview"
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        _call: &ToolCall,
        _args: &Args<'_>,
    ) -> DispatchResult {
        Ok((String::new(), agent.project_overview().await?))
    }
}

struct SourceFileTool;

#[async_trait]
impl Tool for SourceFileTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        tool == "read_source_file" && agent.files_on()
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        _call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        let id = args.main("id");
        let detail = agent
            .source_files
            .get(id.trim())
            .map(|f| f.file.name.clone())
            .unwrap_or_else(|| id.clone());
        let res = agent
            .read_source_file(
                &id,
                args.number("offset").unwrap_or(0),
                &args.string("query").unwrap_or_default(),
                &args.string("path").unwrap_or_default(),
            )
            .await;
        Ok((detail, res))
    }
}

struct AttachmentTool;

#[async_trait]
impl Tool for AttachmentTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        tool == "read_attachment" && agent.turn.files.is_some()
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        _call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        let id = args.main("id");
        let res = agent
            .read_attachment(
                &id,
                args.number("offset").unwrap_or(0),
                &args.string("query").unwrap_or_default(),
                &args.string("path").unwrap_or_default(),
            )
            .await;
        Ok((id, res))
    }
}

struct CreateFileTool;

#[async_trait]
impl Tool for CreateFileTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        tool == "create_file" && agent.proposer.is_some()
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        let name = args.get("name");
        let res = agent.create_file(
            &name,
            // As written: a part's line breaks are part of the file.
            call.args
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
            call.args
                .get("append")
                .and_then(|v| v.as_bool().or_else(|| v.as_str()?.parse().ok()))
                .unwrap_or(false),
        );
        Ok((safe_file_name(&name), res))
    }
}

struct FeedbackTool;

#[async_trait]
impl Tool for FeedbackTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        agent.feedback_on()
            && matches!(tool, "give_feedback" | "list_feedback" | "resolve_feedback")
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        match call.tool.as_str() {
            "give_feedback" => Ok((args.get("kind"), agent.give_feedback(&call.args).await)),
            "list_feedback" => Ok((args.get("kind"), agent.list_feedback(&call.args).await)),
            _ => Ok((args.get("id"), agent.resolve_feedback(&call.args).await)),
        }
    }
}

struct AskQuestionTool;

#[async_trait]
impl Tool for AskQuestionTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        tool == "ask_question" && agent.questions_on()
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        Ok((
            truncate_chars(&args.get("question"), 120),
            agent.ask_question(&call.args).await,
        ))
    }
}

struct MemoryProposalTool;

#[async_trait]
impl Tool for MemoryProposalTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        agent.proposals_on()
            && matches!(
                tool,
                "list_conflicts"
                    | "answer_conflict"
                    | "correct_memory"
                    | "add_memory"
                    | "withdraw_memory"
                    | "add_note"
            )
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        Ok((args.main("memory"), agent.propose(call).await))
    }
}

struct WritebackProposalTool;

#[async_trait]
impl Tool for WritebackProposalTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        matches!(
            tool,
            "propose_jira_issue" | "propose_google_doc" | "propose_slack_message"
        ) && agent.write_offered(tool)
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        Ok((args.main("summary"), agent.propose_write(call).await))
    }
}

struct AgentManagementTool;

#[async_trait]
impl Tool for AgentManagementTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        agent.proposals_on()
            && matches!(
                tool,
                "propose_agent" | "list_agents" | "propose_agent_change"
            )
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        match call.tool.as_str() {
            "propose_agent" => Ok((args.get("name"), agent.propose_agent(&call.args).await)),
            "list_agents" => Ok((args.get("name"), agent.list_agents(&args.get("name")).await)),
            _ => Ok((
                args.get("agent"),
                agent.propose_agent_change(&call.args).await,
            )),
        }
    }
}

struct RunCommandTool;

#[async_trait]
impl Tool for RunCommandTool {
    fn matches(&self, agent: &Agent<'_, '_>, tool: &str) -> bool {
        tool == "run_command"
            && (agent.turn.agent.is_some_and(|a| a.spec.commands) || agent.chat_commands_on())
    }

    async fn execute(
        &self,
        agent: &mut Agent<'_, '_>,
        call: &ToolCall,
        args: &Args<'_>,
    ) -> DispatchResult {
        Ok((
            truncate_chars(&args.get("command"), 120),
            agent.run_command(&call.args).await,
        ))
    }
}
