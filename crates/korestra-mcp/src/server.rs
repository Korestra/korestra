// SPDX-License-Identifier: Apache-2.0
//! MCP server: JSON-RPC dispatch plus a stdio loop (also reusable over HTTP).
//!
//! Notifications (requests without an `id`) never receive a response, per
//! JSON-RPC 2.0. Tool *execution* failures are returned as a tool result with
//! `isError: true` (MCP convention) so the agent sees the failure as data,
//! while protocol errors use JSON-RPC error codes.

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::protocol::{
    initialize_result, tool_result, RpcError, RpcRequest, RpcResponse, CODE_INTERNAL_ERROR,
    CODE_INVALID_PARAMS, CODE_METHOD_NOT_FOUND, CODE_PARSE_ERROR,
};
use crate::tools::{
    AnswerQuestionArgs, AskArgs, ClaimHistoryArgs, ContextArgs, ListAgentRunsArgs, ListChatsArgs,
    ListProjectsArgs, MemoryAskArgs, ProjectIdArgs, RunAgentArgs, SearchMemoryArgs,
    SearchReferencesArgs, ToolProvider, ToolRegistry, WatchSessionArgs,
};

pub struct McpServer<P: ToolProvider> {
    provider: P,
    registry: ToolRegistry,
}

impl<P: ToolProvider> McpServer<P> {
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            registry: ToolRegistry::new(),
        }
    }

    /// A server offering exactly `registry`'s tools.
    pub fn with_registry(provider: P, registry: ToolRegistry) -> Self {
        Self { provider, registry }
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// Access the backing provider (tests assert which tools were invoked).
    pub fn provider(&self) -> &P {
        &self.provider
    }

    /// Handle one parsed JSON-RPC request. Returns `None` for notifications.
    pub async fn handle_request(&self, request: RpcRequest) -> Option<RpcResponse> {
        let id = request.id.clone();
        let response = self.dispatch(request).await;
        match (id, response) {
            (None, _) => None,
            (Some(id), Some(mut resp)) => {
                resp.id = id;
                Some(resp)
            }
            (Some(id), None) => Some(RpcResponse::ok(id, Value::Null)),
        }
    }

    /// Handle one wire line. Returns the response line, or `None` when no
    /// response is due (notifications, or blank input).
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let request: RpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let resp = RpcResponse::err(
                    Value::Null,
                    RpcError::new(CODE_PARSE_ERROR, format!("parse error: {e}")),
                );
                return serde_json::to_string(&resp).ok();
            }
        };
        let resp = self.handle_request(request).await?;
        serde_json::to_string(&resp).ok()
    }

    async fn dispatch(&self, request: RpcRequest) -> Option<RpcResponse> {
        match request.method.as_str() {
            "initialize" => Some(RpcResponse::ok(Value::Null, initialize_result())),
            "notifications/initialized" | "initialized" => None,
            "ping" => Some(RpcResponse::ok(Value::Null, serde_json::json!({}))),
            "tools/list" => Some(RpcResponse::ok(Value::Null, self.registry.list())),
            "tools/call" => Some(self.call_tool(&request.params).await),
            other => Some(RpcResponse::err(
                Value::Null,
                RpcError::new(CODE_METHOD_NOT_FOUND, format!("method not found: {other}")),
            )),
        }
    }

    async fn call_tool(&self, params: &Value) -> RpcResponse {
        let Some(name) = params.get("name").and_then(|n| n.as_str()) else {
            return RpcResponse::err(
                Value::Null,
                RpcError::new(CODE_INVALID_PARAMS, "missing tool name"),
            );
        };
        if self.registry.get(name).is_none() {
            return RpcResponse::err(
                Value::Null,
                RpcError::new(CODE_INVALID_PARAMS, format!("unknown tool: {name}")),
            );
        }
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        let outcome = match name {
            "korestra_health" => self.provider.korestra_health().await,
            "korestra_collection_health" => self.provider.korestra_collection_health().await,
            "korestra_list_projects" => match serde_json::from_value::<ListProjectsArgs>(args) {
                Ok(a) => self.provider.korestra_list_projects(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_project_brief" => match serde_json::from_value::<ProjectIdArgs>(args) {
                Ok(a) => self.provider.korestra_project_brief(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_list_uploads" => match serde_json::from_value::<ProjectIdArgs>(args) {
                Ok(a) => self.provider.korestra_list_uploads(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_repo_map" => match serde_json::from_value::<ProjectIdArgs>(args) {
                Ok(a) => self.provider.korestra_repo_map(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_memory" => match serde_json::from_value::<ProjectIdArgs>(args) {
                Ok(a) => self.provider.korestra_memory(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_search_memory" => match serde_json::from_value::<SearchMemoryArgs>(args) {
                Ok(a) => self.provider.korestra_search_memory(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_memory_ask" => match serde_json::from_value::<MemoryAskArgs>(args) {
                Ok(a) => self.provider.korestra_memory_ask(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_search_references" => {
                match serde_json::from_value::<SearchReferencesArgs>(args) {
                    Ok(a) => self.provider.korestra_search_references(a).await,
                    Err(e) => return invalid_params(e),
                }
            }
            "korestra_claim_history" => match serde_json::from_value::<ClaimHistoryArgs>(args) {
                Ok(a) => self.provider.korestra_claim_history(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_context" => match serde_json::from_value::<ContextArgs>(args) {
                Ok(a) => self.provider.korestra_context(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_ask" => match serde_json::from_value::<AskArgs>(args) {
                Ok(a) => self.provider.korestra_ask(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_watch_session" => match serde_json::from_value::<WatchSessionArgs>(args) {
                Ok(a) => self.provider.korestra_watch_session(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_answer_question" => {
                match serde_json::from_value::<AnswerQuestionArgs>(args) {
                    Ok(a) => self.provider.korestra_answer_question(a).await,
                    Err(e) => return invalid_params(e),
                }
            }
            "korestra_list_chats" => match serde_json::from_value::<ListChatsArgs>(args) {
                Ok(a) => self.provider.korestra_list_chats(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_list_agents" => match serde_json::from_value::<ProjectIdArgs>(args) {
                Ok(a) => self.provider.korestra_list_agents(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_run_agent" => match serde_json::from_value::<RunAgentArgs>(args) {
                Ok(a) => self.provider.korestra_run_agent(a).await,
                Err(e) => return invalid_params(e),
            },
            "korestra_list_agent_runs" => match serde_json::from_value::<ListAgentRunsArgs>(args) {
                Ok(a) => self.provider.korestra_list_agent_runs(a).await,
                Err(e) => return invalid_params(e),
            },
            _ => unreachable!("registry and dispatch are kept in sync"),
        };

        match outcome {
            Ok(value) => {
                let text =
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
                RpcResponse::ok(Value::Null, tool_result(text, false))
            }
            Err(message) => RpcResponse::ok(Value::Null, tool_result(message, true)),
        }
    }

    /// Serve newline-delimited JSON-RPC until EOF.
    pub async fn run<R, W>(&self, reader: R, mut writer: W) -> std::io::Result<()>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await? {
            if let Some(response) = self.handle_line(&line).await {
                writer.write_all(response.as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await?;
            }
        }
        Ok(())
    }
}

fn invalid_params(e: serde_json::Error) -> RpcResponse {
    RpcResponse::err(
        Value::Null,
        RpcError::new(CODE_INVALID_PARAMS, format!("invalid arguments: {e}")),
    )
}

/// Convenience: an internal error response.
pub fn internal_error(message: impl Into<String>) -> RpcResponse {
    RpcResponse::err(Value::Null, RpcError::new(CODE_INTERNAL_ERROR, message))
}
