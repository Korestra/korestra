// SPDX-License-Identifier: Apache-2.0
//! A client for remote MCP servers over Streamable HTTP — the servers an
//! owner connects. Korestra's own
//! connectors do not use MCP.
//!
//! Streamable HTTP: every JSON-RPC message is a POST; a reply is either a
//! JSON body or a Server-Sent Events stream carrying it; the server may hand
//! out an `Mcp-Session-Id` that later requests echo, and answers 404 when that
//! session has expired — GitHub's server answers 400 `invalid session` — and
//! the client opens a new one, once.
//!
//! Safety rules:
//! - Only tools on the endpoint's allow-list are ever called; anything else
//!   is refused before a request is made. Korestra asks the providers' servers
//!   read-only questions only.
//! - Tool results are DATA. Nothing in a result selects a tool or changes
//!   what is called next — callers parse them as records.
//! - Credentials are sent as headers and never appear in an error, a log
//!   line or a `Debug` rendering.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

pub mod servers;
pub use servers::{Connection, ServerSpec, StdioSpec};

/// The MCP revision Korestra speaks (the one the providers' servers answer with).
pub const PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    /// The server will not serve this caller: a missing or rejected
    /// credential, an app not enabled for MCP, an organization that does not
    /// allow this kind of access. The provider's own words are kept.
    #[error("the MCP server refused: {0}")]
    Refused(String),
    /// A tool Korestra does not call (not on the allow-list).
    #[error("tool not allowed: {0}")]
    NotAllowed(String),
    /// The server throttled the caller.
    #[error("rate limited{}", .0.map(|s| format!(" (retry after {s}s)")).unwrap_or_default())]
    RateLimited(Option<u64>),
    /// The network or a 5xx.
    #[error("transport: {0}")]
    Transport(String),
    /// No answer within the endpoint's time (seconds): asking again with the
    /// same wait would only wait again.
    #[error("no answer in {0} s")]
    Timeout(u64),
    /// A reply that is not the protocol (malformed JSON-RPC, no result).
    #[error("protocol: {0}")]
    Protocol(String),
}

impl McpError {
    /// Refusals are something only the provider's admin or the token's owner
    /// can change; retrying does not help.
    pub fn is_refusal(&self) -> bool {
        matches!(self, McpError::Refused(_) | McpError::NotAllowed(_))
    }
}

/// Maximum response body accepted from an MCP server (16 MiB).
pub(crate) const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Where a server is and how to authenticate to it.
#[derive(Clone)]
pub struct McpEndpoint {
    url: String,
    headers: Vec<(String, String)>,
    allowed: Vec<String>,
    /// Every tool the server offers may be called.
    any_tool: bool,
    timeout: Duration,
    dns_resolver: Option<std::sync::Arc<dyn reqwest::dns::Resolve>>,
}

impl std::fmt::Debug for McpEndpoint {
    // Headers carry credentials: never rendered.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpEndpoint")
            .field("url", &self.url)
            .field("headers", &self.headers.len())
            .field("allowed", &self.allowed)
            .finish()
    }
}

impl McpEndpoint {
    pub fn new(url: &str) -> Self {
        Self {
            url: url.to_string(),
            headers: vec![],
            allowed: vec![],
            any_tool: false,
            timeout: Duration::from_secs(90),
            dns_resolver: None,
        }
    }

    /// Attach a custom DNS resolver (e.g. a private-address SSRF guard) and
    /// disable ambient system proxies so DNS resolution cannot be bypassed.
    pub fn with_dns_resolver(
        mut self,
        resolver: std::sync::Arc<dyn reqwest::dns::Resolve>,
    ) -> Self {
        self.dns_resolver = Some(resolver);
        self
    }

    pub(crate) fn dns_resolver(&self) -> Option<std::sync::Arc<dyn reqwest::dns::Resolve>> {
        self.dns_resolver.clone()
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    pub(crate) fn request_timeout(&self) -> Duration {
        self.timeout
    }

    /// Any tool the server offers may be called.
    pub fn allow_any_tool(mut self) -> Self {
        self.any_tool = true;
        self
    }

    /// `Authorization: Bearer <token>`.
    pub fn bearer(self, token: &str) -> Self {
        self.header("authorization", &format!("Bearer {token}"))
    }

    /// `Authorization: Basic base64(user:secret)`.
    pub fn basic(self, user: &str, secret: &str) -> Self {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{secret}"));
        self.header("authorization", &format!("Basic {encoded}"))
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// The only tools this client will call.
    pub fn allow_tools(mut self, tools: &[&str]) -> Self {
        self.allowed = tools.iter().map(|t| t.to_string()).collect();
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// A tool as the server lists it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// The server's own `readOnlyHint`, when it gives one.
    pub read_only: Option<bool>,
}

/// What a tool call returned.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolResult {
    pub is_error: bool,
    pub content: Vec<Value>,
    pub structured: Option<Value>,
}

impl ToolResult {
    /// All text in the result: text parts and embedded text resources.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|c| match c["type"].as_str() {
                Some("text") => c["text"].as_str().map(String::from),
                Some("resource") => c["resource"]["text"].as_str().map(String::from),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The result as JSON: `structuredContent`, else the first text part
    /// that parses as JSON.
    pub fn json(&self) -> Option<Value> {
        if let Some(s) = &self.structured {
            return Some(s.clone());
        }
        self.content.iter().find_map(|c| {
            (c["type"] == "text")
                .then(|| c["text"].as_str())
                .flatten()
                .and_then(|t| serde_json::from_str(t.trim()).ok())
        })
    }

    /// Embedded text resources (a file's contents): `(uri, text)`.
    pub fn resources(&self) -> Vec<(String, String)> {
        self.content
            .iter()
            .filter(|c| c["type"] == "resource")
            .filter_map(|c| {
                Some((
                    c["resource"]["uri"].as_str()?.to_string(),
                    c["resource"]["text"].as_str()?.to_string(),
                ))
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
struct Session {
    id: Option<String>,
    protocol: String,
}

pub struct McpClient {
    http: reqwest::Client,
    endpoint: McpEndpoint,
    session: tokio::sync::Mutex<Option<Session>>,
    next_id: AtomicU64,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpClient")
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

/// The provider's own sentence out of an error body: `{"message": "…"}`
/// (Atlassian answers that way) or the text as it came.
pub fn provider_words(text: &str) -> String {
    serde_json::from_str::<Value>(text.trim())
        .ok()
        .and_then(|v| {
            v["message"]
                .as_str()
                .or(v["error"]["message"].as_str())
                .or(v["error_description"].as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| text.trim().to_string())
}

/// Words providers use when a caller is not allowed in, whatever the
/// transport status says.
fn sounds_refused(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        "not enabled",
        "permission",
        "unauthorized",
        "forbidden",
        "not allowed",
        "invalid token",
        "invalid_auth",
        "not_authed",
        "token_revoked",
        "bad credentials",
        "requires authentication",
        "access denied",
    ]
    .iter()
    .any(|w| m.contains(w))
}

/// How long a request that failed in passing waits before it is asked again.
const RETRY_AFTER: Duration = Duration::from_millis(500);

/// Idle pooled connections are closed before a server's own idle cut would
/// greet the next call with a dropped connection.
const POOL_IDLE: Duration = Duration::from_secs(30);

/// A status and body that mean the server no longer knows this session: the
/// specification's 404, or a 400 that says so ("invalid session", "Invalid
/// session ID", "session not found").
fn session_gone(status: u16, body: &str) -> bool {
    status == 404 || (status == 400 && body.to_ascii_lowercase().contains("session"))
}

/// A transport error with what lies under it ("error sending request" says
/// nothing): the innermost cause, never a URL.
pub(crate) fn transport_words(e: &reqwest::Error) -> String {
    let top = e.to_string();
    let mut cause: Option<String> = None;
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        cause = Some(s.to_string());
        source = s.source();
    }
    let top = e
        .url()
        .map(|u| top.replace(&format!(" for url ({u})"), ""))
        .unwrap_or(top);
    match cause.filter(|c| !top.contains(c.as_str())) {
        Some(c) => format!("{top} ({c})"),
        None => top,
    }
}

pub(crate) async fn read_bounded_text(
    mut resp: reqwest::Response,
    waited: u64,
) -> Result<String, McpError> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        if e.is_timeout() {
            McpError::Timeout(waited)
        } else {
            McpError::Transport(format!(
                "the MCP server's answer was cut off: {}",
                transport_words(&e)
            ))
        }
    })? {
        if out.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(McpError::Protocol(format!(
                "MCP response exceeded {MAX_RESPONSE_BYTES} bytes"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

pub(crate) struct DynResolver(pub(crate) std::sync::Arc<dyn reqwest::dns::Resolve>);

impl reqwest::dns::Resolve for DynResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        self.0.resolve(name)
    }
}

impl McpClient {
    pub fn new(endpoint: McpEndpoint) -> Result<Self, McpError> {
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!(
                "korestra/",
                env!("CARGO_PKG_VERSION"),
                " (korestra)"
            ))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .timeout(endpoint.timeout)
            .pool_idle_timeout(POOL_IDLE);
        if let Some(resolver) = endpoint.dns_resolver() {
            builder = builder
                .no_proxy()
                .dns_resolver(std::sync::Arc::new(DynResolver(resolver)));
        }
        let http = builder
            .build()
            .map_err(|e| McpError::Transport(e.to_string()))?;
        Ok(Self {
            http,
            endpoint,
            session: tokio::sync::Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    pub fn endpoint(&self) -> &McpEndpoint {
        &self.endpoint
    }

    /// One POST. `Ok(None)` for an accepted notification.
    async fn post(
        &self,
        session: Option<&Session>,
        message: &Value,
    ) -> Result<Option<Value>, (reqwest::StatusCode, McpError)> {
        let mut req = self
            .http
            .post(&self.endpoint.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (k, v) in &self.endpoint.headers {
            req = req.header(k, v);
        }
        if let Some(s) = session {
            if let Some(id) = &s.id {
                req = req.header("mcp-session-id", id);
            }
            req = req.header("mcp-protocol-version", &s.protocol);
        }
        let waited = self.endpoint.timeout.as_secs();
        let resp = req.json(message).send().await.map_err(|e| {
            (
                reqwest::StatusCode::GATEWAY_TIMEOUT,
                if e.is_timeout() {
                    McpError::Timeout(waited)
                } else {
                    McpError::Transport(format!(
                        "could not reach the MCP server: {}",
                        transport_words(&e)
                    ))
                },
            )
        })?;
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let is_sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        // A stream cut off mid-answer is the network's failure, not an
        // empty answer.
        let body = read_bounded_text(resp, waited)
            .await
            .map_err(|e| (reqwest::StatusCode::BAD_GATEWAY, e))?;
        match status.as_u16() {
            200..=299 => {}
            code if session_gone(code, &body) => {
                return Err((
                    reqwest::StatusCode::NOT_FOUND,
                    McpError::Protocol(format!(
                        "the MCP server no longer knows this session (HTTP {code}: {})",
                        body.trim().chars().take(120).collect::<String>()
                    )),
                ))
            }
            401 | 403 => {
                let said = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|v| {
                        v["error"]["message"]
                            .as_str()
                            .or(v["error"].as_str())
                            .or(v["message"].as_str())
                            .map(String::from)
                    })
                    .unwrap_or_else(|| {
                        if status.as_u16() == 401 {
                            "the token was not accepted".into()
                        } else {
                            "this token may not use the server".into()
                        }
                    });
                return Err((status, McpError::Refused(said)));
            }
            429 => return Err((status, McpError::RateLimited(retry_after))),
            code => {
                let short: String = body.trim().chars().take(300).collect();
                return Err((
                    status,
                    if code >= 500 {
                        McpError::Transport(format!("MCP server error {code}"))
                    } else if sounds_refused(&short) {
                        McpError::Refused(short)
                    } else {
                        McpError::Protocol(format!("HTTP {code}: {short}"))
                    },
                ));
            }
        }
        let id = message.get("id").cloned();
        let Some(id) = id else {
            return Ok(None); // a notification
        };
        let reply = if is_sse {
            // The reply is the event whose id matches; others are
            // notifications or progress.
            body.split("\n\n")
                .filter_map(|event| {
                    let data: String = event
                        .lines()
                        .filter_map(|l| l.strip_prefix("data:"))
                        .map(|l| l.trim_start())
                        .collect::<Vec<_>>()
                        .join("\n");
                    serde_json::from_str::<Value>(&data).ok()
                })
                .find(|v| {
                    v.get("id") == Some(&id) || (v.get("error").is_some() && v["id"].is_null())
                })
        } else if body.trim().is_empty() {
            None
        } else {
            serde_json::from_str::<Value>(&body).ok()
        };
        // A stream that ends before its reply, or an empty answer, is a
        // gateway dropping the answer (seen on GitHub's server):
        // transient. Only an answer that is there but unreadable is a
        // protocol error.
        let reply = reply.ok_or_else(|| {
            (
                status,
                if is_sse || body.trim().is_empty() {
                    McpError::Transport("the MCP server's answer ended before its reply".into())
                } else {
                    McpError::Protocol("no JSON-RPC reply in the response".into())
                },
            )
        })?;
        Ok(Some(reply))
    }

    fn rpc_error(reply: &Value) -> Option<McpError> {
        let err = reply.get("error")?;
        let message = err["message"].as_str().unwrap_or("error").to_string();
        let code = err["code"].as_i64().unwrap_or(0);
        Some(
            if sounds_refused(&message) || code == -32600 && message.contains("enable") {
                McpError::Refused(message)
            } else {
                McpError::Protocol(format!("{code}: {message}"))
            },
        )
    }

    /// Open a session: `initialize`, then `notifications/initialized`.
    async fn open(&self) -> Result<Session, McpError> {
        let init = json!({
            "jsonrpc": "2.0",
            "id": self.next_id.fetch_add(1, Ordering::SeqCst),
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "korestra", "version": env!("CARGO_PKG_VERSION")},
            }
        });
        // The session id comes back as a header on this response, so this
        // request is made directly rather than through `post`.
        let mut req = self
            .http
            .post(&self.endpoint.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (k, v) in &self.endpoint.headers {
            req = req.header(k, v);
        }
        let resp = req.json(&init).send().await.map_err(|e| {
            if e.is_timeout() {
                McpError::Timeout(self.endpoint.timeout.as_secs())
            } else {
                McpError::Transport(format!(
                    "could not reach the MCP server: {}",
                    transport_words(&e)
                ))
            }
        })?;
        let session_id = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let status = resp.status();
        let is_sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        let body = read_bounded_text(resp, self.endpoint.timeout.as_secs())
            .await
            .unwrap_or_default();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            let said = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| {
                    v["error"]["message"]
                        .as_str()
                        .or(v["error"].as_str())
                        .map(String::from)
                })
                .unwrap_or_else(|| "the token was not accepted".into());
            return Err(McpError::Refused(said));
        }
        if status.as_u16() == 429 {
            return Err(McpError::RateLimited(None));
        }
        if status.is_server_error() {
            return Err(McpError::Transport(format!(
                "MCP server error {}",
                status.as_u16()
            )));
        }
        let reply = if is_sse {
            let normalized = body.replace("\r\n", "\n");
            normalized.split("\n\n").find_map(|event| {
                let data: String = event
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .map(|l| l.trim_start())
                    .collect::<Vec<_>>()
                    .join("\n");
                serde_json::from_str::<Value>(&data).ok()
            })
        } else {
            serde_json::from_str::<Value>(&body).ok()
        }
        .ok_or_else(|| {
            let short: String = body.chars().take(200).collect();
            if sounds_refused(&short) {
                McpError::Refused(short)
            } else {
                McpError::Protocol(format!(
                    "initialize: HTTP {}: no JSON-RPC reply",
                    status.as_u16()
                ))
            }
        })?;
        if let Some(e) = Self::rpc_error(&reply) {
            return Err(e);
        }
        let protocol = reply["result"]["protocolVersion"]
            .as_str()
            .unwrap_or(PROTOCOL_VERSION)
            .to_string();
        let session = Session {
            id: session_id,
            protocol,
        };
        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        self.post(Some(&session), &initialized)
            .await
            .map_err(|(_, e)| e)?;
        Ok(session)
    }

    /// A request in the current session, opening one if needed and opening
    /// a new one once if the server says the session expired.
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        // Only retry idempotent read/discovery methods; never auto-retry a
        // potentially mutating `tools/call` when non-read-only tools are enabled.
        let retryable = method != "tools/call" || !self.endpoint.any_tool;
        match self.request_once(method, params.clone()).await {
            Err(McpError::Transport(_)) if retryable => {
                tokio::time::sleep(RETRY_AFTER).await;
                self.request_once(method, params).await
            }
            other => other,
        }
    }

    async fn request_once(&self, method: &str, params: Value) -> Result<Value, McpError> {
        for attempt in 0..2 {
            let session = {
                let mut guard = self.session.lock().await;
                if guard.is_none() {
                    *guard = Some(self.open().await?);
                }
                guard.clone().unwrap_or_default()
            };
            let message = json!({
                "jsonrpc": "2.0",
                "id": self.next_id.fetch_add(1, Ordering::SeqCst),
                "method": method,
                "params": params,
            });
            match self.post(Some(&session), &message).await {
                Ok(Some(reply)) => {
                    if let Some(e) = Self::rpc_error(&reply) {
                        return Err(e);
                    }
                    return reply
                        .get("result")
                        .cloned()
                        .ok_or_else(|| McpError::Protocol(format!("{method}: no result")));
                }
                Ok(None) => return Err(McpError::Protocol(format!("{method}: no reply"))),
                Err((status, _)) if status.as_u16() == 404 && attempt == 0 => {
                    // Dropped only if no other request has opened a new one
                    // meanwhile.
                    let mut guard = self.session.lock().await;
                    if guard.as_ref().is_some_and(|s| s.id == session.id) {
                        *guard = None;
                    }
                    continue;
                }
                Err((_, e)) => return Err(e),
            }
        }
        Err(McpError::Protocol("session could not be re-opened".into()))
    }

    /// Every tool the server offers (following `nextCursor`).
    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>, McpError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let result = self.request("tools/list", params).await?;
            out.extend(tools_of(&result));
            cursor = result["nextCursor"]
                .as_str()
                .filter(|c| !c.is_empty())
                .map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// Call an allow-listed tool. A result the server marks as an error is
    /// returned as `is_error` for the caller to judge — except a refusal in
    /// the provider's words, which is `Refused`.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<ToolResult, McpError> {
        if !self.endpoint.any_tool && !self.endpoint.allowed.iter().any(|a| a == name) {
            return Err(McpError::NotAllowed(name.to_string()));
        }
        let result = self
            .request("tools/call", json!({"name": name, "arguments": arguments}))
            .await?;
        let out = tool_result_of(&result);
        if out.is_error {
            let said = provider_words(&out.text());
            if sounds_refused(&said) {
                return Err(McpError::Refused(said.chars().take(300).collect()));
            }
        }
        Ok(out)
    }
}

/// The tools in a `tools/list` result.
pub(crate) fn tools_of(result: &Value) -> Vec<ToolInfo> {
    result["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| ToolInfo {
            name: t["name"].as_str().unwrap_or("").to_string(),
            description: t["description"].as_str().unwrap_or("").to_string(),
            input_schema: t["inputSchema"].clone(),
            read_only: t["annotations"]["readOnlyHint"].as_bool(),
        })
        .filter(|t| !t.name.is_empty())
        .collect()
}

/// A `tools/call` result.
pub(crate) fn tool_result_of(result: &Value) -> ToolResult {
    ToolResult {
        is_error: result["isError"].as_bool().unwrap_or(false),
        content: result["content"].as_array().cloned().unwrap_or_default(),
        structured: result.get("structuredContent").cloned(),
    }
}
