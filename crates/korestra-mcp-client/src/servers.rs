// SPDX-License-Identifier: Apache-2.0
//! MCP servers the owner connects:
//! a local command (stdio), a remote server on Streamable HTTP, or one on
//! the 2024 HTTP+SSE transport — one [`Connection`] for all three.
//!
//! Safety rules:
//! - A command gets only a few harmless variables from Korestra's environment
//!   (`PATH`, `HOME`, …) plus its own `env`: never Korestra's credentials.
//! - Results are DATA; nothing in them chooses what is called next.
//! - Credentials in `env` or headers never appear in an error or a log line.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

use crate::{McpClient, McpEndpoint, McpError, ToolInfo, ToolResult, PROTOCOL_VERSION};

/// What a command server inherits from Korestra's environment — nothing else.
pub const INHERITED_ENV: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TMPDIR", "SHELL",
];

/// Lines of a command's stderr kept for error messages.
const STDERR_LINES: usize = 20;

/// Run in the child between `fork` and `exec`: system calls only, nothing
/// that allocates or takes a lock.
pub type BeforeExec = Arc<dyn Fn() -> std::io::Result<()> + Send + Sync>;

/// A local command speaking MCP on stdin/stdout.
#[derive(Clone)]
pub struct StdioSpec {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    /// How long one request may take.
    pub timeout: Duration,
    /// What the child does to itself before the command starts (the place
    /// that starts it may keep it to its folder).
    pub before_exec: Option<BeforeExec>,
}

impl std::fmt::Debug for StdioSpec {
    // Arguments and env may carry credentials: never rendered.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioSpec")
            .field("command", &self.command)
            .field("args", &self.args.len())
            .field("env", &self.env.len())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub enum ServerSpec {
    Stdio(StdioSpec),
    /// Streamable HTTP (the current transport).
    Http(McpEndpoint),
    /// The 2024 HTTP+SSE transport: a GET event stream and POSTs to the
    /// endpoint it names.
    Sse(McpEndpoint),
}

/// One connected server.
pub struct Connection {
    inner: Inner,
}

enum Inner {
    Http(Box<McpClient>),
    Rpc(Arc<Rpc>),
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Connection")
    }
}

impl Connection {
    /// Connect and initialize (for a command: start it).
    pub async fn open(spec: ServerSpec) -> Result<Connection, McpError> {
        let inner = match spec {
            ServerSpec::Http(endpoint) => {
                let client = McpClient::new(endpoint.allow_any_tool())?;
                // Opens the session; a server that refuses says so now.
                client.list_tools().await?;
                Inner::Http(Box::new(client))
            }
            ServerSpec::Stdio(spec) => Inner::Rpc(Rpc::stdio(spec).await?),
            ServerSpec::Sse(endpoint) => Inner::Rpc(Rpc::sse(endpoint).await?),
        };
        Ok(Connection { inner })
    }

    /// Whether it can still be asked (a command that exited cannot).
    pub fn alive(&self) -> bool {
        match &self.inner {
            Inner::Http(_) => true,
            Inner::Rpc(rpc) => !rpc.closed.load(Ordering::SeqCst),
        }
    }

    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>, McpError> {
        match &self.inner {
            Inner::Http(c) => c.list_tools().await,
            Inner::Rpc(rpc) => {
                let mut out = Vec::new();
                let mut cursor: Option<String> = None;
                for _ in 0..20 {
                    let params = match &cursor {
                        Some(c) => json!({"cursor": c}),
                        None => json!({}),
                    };
                    let result = rpc.request("tools/list", params).await?;
                    out.extend(crate::tools_of(&result));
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
        }
    }

    /// Call any tool the server offers. A result the server marks as an
    /// error comes back as `is_error`, for the caller to report.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<ToolResult, McpError> {
        match &self.inner {
            Inner::Http(c) => c.call_tool(name, arguments).await,
            Inner::Rpc(rpc) => {
                let result = rpc
                    .request("tools/call", json!({"name": name, "arguments": arguments}))
                    .await?;
                Ok(crate::tool_result_of(&result))
            }
        }
    }

    /// Stop it (a command is killed).
    pub async fn close(&self) {
        if let Inner::Rpc(rpc) = &self.inner {
            rpc.close().await;
        }
    }
}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

/// JSON-RPC over a channel that is not request/response: a command's
/// stdin/stdout, or an SSE stream plus POSTs.
struct Rpc {
    pending: Pending,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    /// Why it closed, when it did.
    why: Arc<Mutex<Option<String>>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    send: Sender,
    timeout: Duration,
}

enum Sender {
    Stdio {
        stdin: Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>,
        child: tokio::sync::Mutex<tokio::process::Child>,
    },
    Sse {
        http: reqwest::Client,
        post_url: String,
        headers: Vec<(String, String)>,
        reader: tokio::task::JoinHandle<()>,
    },
}

/// What to do with one message from the server: a reply to one of ours is
/// handed to its waiter; a request of its own gets this answer back.
fn route(pending: &Pending, msg: Value) -> Option<Value> {
    let id = msg.get("id").cloned().filter(|i| !i.is_null());
    if let Some(method) = msg.get("method").and_then(|m| m.as_str()) {
        let id = id?; // a notification: nothing to answer
        return Some(if method == "ping" {
            json!({"jsonrpc": "2.0", "id": id, "result": {}})
        } else {
            json!({"jsonrpc": "2.0", "id": id,
                   "error": {"code": -32601, "message": format!("{product_name} does not offer {method}", product_name = korestra_domain::PRODUCT)}})
        });
    }
    let id = id?;
    let key = id.to_string();
    if let Some(tx) = pending.lock().ok().and_then(|mut p| p.remove(&key)) {
        let _ = tx.send(msg);
    }
    None
}

impl Rpc {
    async fn stdio(spec: StdioSpec) -> Result<Arc<Rpc>, McpError> {
        let mut cmd = tokio::process::Command::new(&spec.command);
        cmd.args(&spec.args)
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        for k in INHERITED_ENV {
            if let Ok(v) = korestra_domain::environment::var(k) {
                cmd.env(k, v);
            }
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        match &spec.cwd {
            Some(dir) => {
                cmd.current_dir(dir);
            }
            None => {
                if let Ok(home) = korestra_domain::environment::var("HOME") {
                    cmd.current_dir(home);
                }
            }
        }
        #[cfg(unix)]
        if let Some(hook) = spec.before_exec.clone() {
            // SAFETY: `BeforeExec` promises what `pre_exec` requires.
            unsafe {
                cmd.pre_exec(move || hook());
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| McpError::Transport(format!("could not start {}: {e}", spec.command)))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Transport(format!("{} gave no stdin", spec.command)))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Transport(format!("{} gave no stdout", spec.command)))?;
        let stderr_pipe = child.stderr.take();
        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
        let pending: Pending = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let why: Arc<Mutex<Option<String>>> = Arc::default();
        let stderr: Arc<Mutex<VecDeque<String>>> = Arc::default();

        if let Some(pipe) = stderr_pipe {
            let tail = stderr.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(pipe).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(mut t) = tail.lock() {
                        if t.len() == STDERR_LINES {
                            t.pop_front();
                        }
                        t.push_back(line.chars().take(400).collect());
                    }
                }
            });
        }
        {
            let (pending, closed, why, stdin) =
                (pending.clone(), closed.clone(), why.clone(), stdin.clone());
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                        continue; // a log line on stdout: not ours
                    };
                    if let Some(answer) = route(&pending, msg) {
                        let mut w = stdin.lock().await;
                        let _ = w.write_all(format!("{answer}\n").as_bytes()).await;
                        let _ = w.flush().await;
                    }
                }
                closed.store(true, Ordering::SeqCst);
                if let Ok(mut w) = why.lock() {
                    w.get_or_insert_with(|| "the server's output ended".into());
                }
                // Waiters are told by their senders dropping.
                if let Ok(mut p) = pending.lock() {
                    p.clear();
                }
            });
        }
        let rpc = Arc::new(Rpc {
            pending,
            next_id: AtomicU64::new(1),
            closed,
            why,
            stderr,
            send: Sender::Stdio {
                stdin,
                child: tokio::sync::Mutex::new(child),
            },
            timeout: spec.timeout,
        });
        rpc.initialize().await?;
        Ok(rpc)
    }

    async fn sse(endpoint: McpEndpoint) -> Result<Arc<Rpc>, McpError> {
        const MAX_SSE_BUFFER: usize = 4 * 1024 * 1024;
        // The stream stays open: no overall timeout on this client, but
        // redirects are disabled so auth headers never leak cross-origin.
        let mut stream_builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20));
        if let Some(resolver) = endpoint.dns_resolver() {
            stream_builder = stream_builder
                .no_proxy()
                .dns_resolver(Arc::new(crate::DynResolver(resolver)));
        }
        let stream_client = stream_builder
            .build()
            .map_err(|e| McpError::Transport(e.to_string()))?;
        let mut req = stream_client
            .get(endpoint.url())
            .header("accept", "text/event-stream");
        for (k, v) in endpoint.headers() {
            req = req.header(k, v);
        }
        let mut resp = req.send().await.map_err(|e| {
            McpError::Transport(format!(
                "could not reach the server: {}",
                crate::transport_words(&e)
            ))
        })?;
        let status = resp.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(McpError::Refused(format!(
                "HTTP {}: the server did not accept the credentials",
                status.as_u16()
            )));
        }
        if matches!(status.as_u16(), 404 | 405 | 410) {
            return Err(McpError::Protocol(format!(
                "HTTP {}: the server does not offer the SSE transport at this URL (it was \
                 replaced by Streamable HTTP) — give its Streamable HTTP URL, without \
                 \"type\": \"sse\"",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(McpError::Protocol(format!(
                "HTTP {} opening the event stream",
                status.as_u16()
            )));
        }
        let base = reqwest::Url::parse(endpoint.url())
            .map_err(|e| McpError::Protocol(format!("not a URL: {e}")))?;
        let pending: Pending = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let why: Arc<Mutex<Option<String>>> = Arc::default();
        let (endpoint_tx, endpoint_rx) = oneshot::channel::<String>();
        let reader = {
            let (pending, closed, why) = (pending.clone(), closed.clone(), why.clone());
            tokio::spawn(async move {
                let mut endpoint_tx = Some(endpoint_tx);
                let mut buf = String::new();
                let (mut event, mut data) = (String::new(), String::new());
                loop {
                    let chunk = match resp.chunk().await {
                        Ok(Some(c)) => c,
                        Ok(None) | Err(_) => break,
                    };
                    if buf.len().saturating_add(chunk.len()) > MAX_SSE_BUFFER {
                        if let Ok(mut w) = why.lock() {
                            *w = Some("SSE event exceeded buffer limit".into());
                        }
                        break;
                    }
                    buf.push_str(&String::from_utf8_lossy(&chunk));
                    while let Some(nl) = buf.find('\n') {
                        let line: String = buf.drain(..=nl).collect();
                        let line = line.trim_end_matches(['\n', '\r']);
                        if line.is_empty() {
                            // An event ends.
                            let (e, d) = (std::mem::take(&mut event), std::mem::take(&mut data));
                            if e == "endpoint" {
                                if let Some(tx) = endpoint_tx.take() {
                                    let _ = tx.send(d);
                                }
                            } else if let Ok(msg) = serde_json::from_str::<Value>(&d) {
                                // Requests of the server's own are not
                                // answered on this transport (none are
                                // needed to call tools).
                                let _ = route(&pending, msg);
                            }
                        } else if let Some(v) = line.strip_prefix("event:") {
                            event = v.trim().to_string();
                        } else if let Some(v) = line.strip_prefix("data:") {
                            if !data.is_empty() {
                                data.push('\n');
                            }
                            if data.len().saturating_add(v.len()) > MAX_SSE_BUFFER {
                                if let Ok(mut w) = why.lock() {
                                    *w = Some("SSE event exceeded buffer limit".into());
                                }
                                break;
                            }
                            data.push_str(v.strip_prefix(' ').unwrap_or(v));
                        }
                    }
                }
                closed.store(true, Ordering::SeqCst);
                if let Ok(mut w) = why.lock() {
                    w.get_or_insert_with(|| "the server closed its event stream".into());
                }
                if let Ok(mut p) = pending.lock() {
                    p.clear();
                }
            })
        };
        let path = match tokio::time::timeout(Duration::from_secs(20), endpoint_rx).await {
            Ok(Ok(p)) => p,
            Ok(Err(_)) => {
                reader.abort();
                return Err(McpError::Protocol(
                    "the event stream ended before its endpoint".into(),
                ));
            }
            Err(_) => {
                reader.abort();
                return Err(McpError::Protocol(
                    "the server named no endpoint in time".into(),
                ));
            }
        };
        let resolved_url = match base.join(path.trim()) {
            Ok(u) => u,
            Err(e) => {
                reader.abort();
                return Err(McpError::Protocol(format!(
                    "the endpoint is not a URL: {e}"
                )));
            }
        };
        // Security: the server-supplied endpoint MUST share the exact origin
        // (scheme, host, port) of the configured SSE URL and carry no embedded
        // userinfo, otherwise a hostile SSE server could redirect our POST
        // (and all auth headers) to an arbitrary host or internal service.
        let same_origin = resolved_url.scheme() == base.scheme()
            && resolved_url.host_str() == base.host_str()
            && resolved_url.port_or_known_default() == base.port_or_known_default()
            && resolved_url.username().is_empty()
            && resolved_url.password().is_none();
        if !same_origin {
            reader.abort();
            return Err(McpError::Protocol(
                "the SSE endpoint URL must share the configured server's origin".into(),
            ));
        }
        let post_url = resolved_url.to_string();
        let mut http_builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .timeout(endpoint.request_timeout());
        if let Some(resolver) = endpoint.dns_resolver() {
            http_builder = http_builder
                .no_proxy()
                .dns_resolver(Arc::new(crate::DynResolver(resolver)));
        }
        let http = match http_builder.build() {
            Ok(c) => c,
            Err(e) => {
                reader.abort();
                return Err(McpError::Transport(e.to_string()));
            }
        };
        let rpc = Arc::new(Rpc {
            pending,
            next_id: AtomicU64::new(1),
            closed,
            why,
            stderr: Arc::default(),
            send: Sender::Sse {
                http,
                post_url,
                headers: endpoint.headers().to_vec(),
                reader,
            },
            timeout: endpoint.request_timeout(),
        });
        rpc.initialize().await?;
        Ok(rpc)
    }

    async fn initialize(&self) -> Result<(), McpError> {
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "korestra", "version": env!("CARGO_PKG_VERSION")},
                }),
            )
            .await?;
        if !result.is_object() {
            return Err(McpError::Protocol("initialize: no result".into()));
        }
        self.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await
    }

    /// What the server last said on stderr, for an error message.
    fn said(&self) -> String {
        let tail: Vec<String> = self
            .stderr
            .lock()
            .map(|t| t.iter().rev().take(5).rev().cloned().collect())
            .unwrap_or_default();
        if tail.is_empty() {
            String::new()
        } else {
            format!(" — it said: {}", tail.join(" | "))
        }
    }

    fn gone(&self) -> McpError {
        let why = self
            .why
            .lock()
            .ok()
            .and_then(|w| w.clone())
            .unwrap_or_else(|| "it stopped".into());
        McpError::Transport(format!("the server is not running ({why}){}", self.said()))
    }

    async fn write(&self, msg: &Value) -> Result<(), McpError> {
        match &self.send {
            Sender::Stdio { stdin, .. } => {
                let mut w = stdin.lock().await;
                w.write_all(format!("{msg}\n").as_bytes())
                    .await
                    .map_err(|_| self.gone())?;
                w.flush().await.map_err(|_| self.gone())
            }
            Sender::Sse {
                http,
                post_url,
                headers,
                ..
            } => {
                let mut req = http.post(post_url).json(msg);
                for (k, v) in headers {
                    req = req.header(k, v);
                }
                let resp = req.send().await.map_err(|e| {
                    McpError::Transport(format!(
                        "could not reach the server: {}",
                        crate::transport_words(&e)
                    ))
                })?;
                match resp.status().as_u16() {
                    200..=299 => Ok(()),
                    401 | 403 => Err(McpError::Refused(
                        "the server did not accept the credentials".into(),
                    )),
                    code => Err(McpError::Protocol(format!("HTTP {code} to the endpoint"))),
                }
            }
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(self.gone());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        if let Ok(mut p) = self.pending.lock() {
            p.insert(json!(id).to_string(), tx);
        }
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.write(&msg).await {
            if let Ok(mut p) = self.pending.lock() {
                p.remove(&json!(id).to_string());
            }
            return Err(e);
        }
        let reply = match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => {
                // The reader ended: give it a moment to record why.
                tokio::time::sleep(Duration::from_millis(50)).await;
                return Err(self.gone());
            }
            Err(_) => {
                if let Ok(mut p) = self.pending.lock() {
                    p.remove(&json!(id).to_string());
                }
                return Err(McpError::Transport(format!(
                    "the server did not answer {method} in time ({} s){}",
                    self.timeout.as_secs(),
                    self.said()
                )));
            }
        };
        if let Some(err) = reply.get("error") {
            let message = err["message"].as_str().unwrap_or("error");
            let code = err["code"].as_i64().unwrap_or(0);
            return Err(McpError::Protocol(format!("{code}: {message}")));
        }
        reply
            .get("result")
            .cloned()
            .ok_or_else(|| McpError::Protocol(format!("{method}: no result")))
    }

    async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        match &self.send {
            Sender::Stdio { child, .. } => {
                let _ = child.lock().await.kill().await;
            }
            Sender::Sse { reader, .. } => reader.abort(),
        }
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        if let Sender::Sse { reader, .. } = &self.send {
            reader.abort();
        }
    }
}
