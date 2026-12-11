// SPDX-License-Identifier: Apache-2.0
//! MCP servers the owner connects, used by the models.
//! LOCAL mode only.
//!
//! The owner pastes the `mcpServers` JSON other MCP hosts use. Each entry is
//! kept sealed (`mcp_servers.sealed`); what is shown back hides every `env`
//! and header value and anything credential-shaped behind [`HIDDEN`], and a
//! hidden value saved again keeps what is stored. Servers are connected once
//! and reused by every chat turn and agent run; their tools reach the models
//! as `mcp__<server>__<tool>`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::Json;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use korestra_mcp_client::{Connection, McpError, ToolInfo, ToolResult};

use crate::caller::{ApiError, Caller};
use crate::AppState;

/// What a hidden value is shown as; saved again, it keeps the stored value.
pub const HIDDEN: &str = "••••••••";
/// How long a server may take to start and list its tools (`npx` may
/// download first).
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How long one tool call may take; what an entry is, and how it is reached
/// (the same code here and at another place).
pub use korestra_exec::mcp::{
    always_allow_of, connection_changed, connection_entry, kind_of, set_always_allow, spec_of,
    spec_of_with_dns, AlwaysAllow, CALL_TIMEOUT,
};
/// A server that failed to start is not tried again, by a turn, for this
/// long (the Test button tries at once).
const RETRY_AFTER: Duration = Duration::from_secs(120);
/// Tools shown to the model, per server and in all.
pub const MAX_TOOLS_PER_SERVER: usize = 120;
pub const MAX_TOOLS: usize = 400;
/// Above either limit, MCP tools are discovered on demand with
/// `mcp_search_tools` and invoked via `mcp_call_tool` so `toolConfig` stays
/// static and prompt caching is never invalidated.
pub const DIRECT_MAX_TOOLS: usize = 20;
pub const DIRECT_MAX_SCHEMA_TOKENS: usize = 4_000;
/// Maximum tools returned by one `mcp_search_tools` call.
pub const SEARCH_MAX_RESULTS: usize = 15;

/// Names a server may have: letters, digits, `-`, `_`, at most 48, no `__`
/// (tool names are `mcp__<server>__<tool>`).
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    first_ok
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !name.contains("__")
}

/// The servers in a configuration: `{"mcpServers": {...}}` or the map itself.
pub fn servers_of(config: &Value) -> Result<Vec<(String, Value)>, String> {
    let map = match config.get("mcpServers") {
        Some(m) => m,
        None => config,
    };
    let Some(map) = map.as_object() else {
        return Err("give {\"mcpServers\": {\"name\": {…}}}".into());
    };
    let mut out = Vec::new();
    for (name, entry) in map {
        if !valid_name(name) {
            return Err(format!(
                "{name:?}: a server name is letters, digits, - and _ (at most 48, no __)"
            ));
        }
        kind_of(name, entry)?;
        out.push((name.clone(), entry.clone()));
    }
    Ok(out)
}

/// A name that suggests a secret follows or is inside (`--api-key`,
/// `token=`).
fn secret_word(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    [
        "key",
        "token",
        "secret",
        "password",
        "passwd",
        "auth",
        "credential",
        "bearer",
    ]
    .iter()
    .any(|w| s.contains(w))
}

/// What is shown of an entry: env and header values, credential-shaped
/// arguments, arguments after a secret-sounding flag, and secret-sounding
/// URL query values hidden.
pub fn masked(entry: &Value) -> Value {
    let mut out = entry.clone();
    for key in ["env", "headers"] {
        if let Some(m) = out.get_mut(key).and_then(|v| v.as_object_mut()) {
            for v in m.values_mut() {
                *v = json!(HIDDEN);
            }
        }
    }
    if let Some(args) = out.get_mut("args").and_then(|v| v.as_array_mut()) {
        let mut after_flag = false;
        for a in args.iter_mut() {
            let text = a.as_str().unwrap_or("").to_string();
            let hide = after_flag || korestra_model::contains_secret_shape(&text) || {
                // `--api-key=abc`
                text.starts_with('-')
                    && text
                        .split_once('=')
                        .is_some_and(|(k, v)| secret_word(k) && !v.is_empty())
            };
            after_flag = text.starts_with('-') && !text.contains('=') && secret_word(&text);
            if hide {
                *a = match text.split_once('=') {
                    Some((k, _)) if k.starts_with('-') => json!(format!("{k}={HIDDEN}")),
                    _ => json!(HIDDEN),
                };
            }
        }
    }
    if let Some(u) = out.get("url").and_then(|v| v.as_str()).map(String::from) {
        out["url"] = json!(masked_url(&u));
    }
    out
}

fn masked_url(u: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(u) else {
        return u.to_string();
    };
    if url.password().is_some() {
        let _ = url.set_password(Some(HIDDEN));
    }
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            let hide = secret_word(&k) || korestra_model::contains_secret_shape(&v);
            (
                k.to_string(),
                if hide {
                    HIDDEN.to_string()
                } else {
                    v.to_string()
                },
            )
        })
        .collect();
    if !pairs.is_empty() {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    // Keep the placeholder readable (not percent-encoded).
    url.to_string().replace(&urlencode(HIDDEN), HIDDEN)
}

fn urlencode(s: &str) -> String {
    s.bytes().map(|b| format!("%{b:02X}")).collect()
}

/// An entry as saved: every text equal to what was shown for the stored
/// entry at the same place is the stored text; a placeholder anywhere else
/// is refused.
pub fn unmasked(name: &str, new: &Value, stored: Option<&Value>) -> Result<Value, String> {
    let shown = stored.map(masked);
    fn walk(
        name: &str,
        path: &str,
        new: &Value,
        shown: Option<&Value>,
        stored: Option<&Value>,
    ) -> Result<Value, String> {
        match new {
            Value::String(s) => {
                if let (Some(Value::String(sh)), Some(st)) = (shown, stored) {
                    if sh == s {
                        return Ok(st.clone());
                    }
                }
                if s.contains(HIDDEN) {
                    return Err(format!(
                        "{name}: {path} is hidden and nothing is stored for it — type the value"
                    ));
                }
                Ok(new.clone())
            }
            Value::Array(a) => Ok(Value::Array(
                a.iter()
                    .enumerate()
                    .map(|(i, v)| {
                        walk(
                            name,
                            &format!("{path}[{i}]"),
                            v,
                            shown.and_then(|s| s.get(i)),
                            stored.and_then(|s| s.get(i)),
                        )
                    })
                    .collect::<Result<_, _>>()?,
            )),
            Value::Object(o) => Ok(Value::Object(
                o.iter()
                    .map(|(k, v)| {
                        walk(
                            name,
                            &format!("{path}.{k}"),
                            v,
                            shown.and_then(|s| s.get(k)),
                            stored.and_then(|s| s.get(k)),
                        )
                        .map(|v| (k.clone(), v))
                    })
                    .collect::<Result<_, _>>()?,
            )),
            other => Ok(other.clone()),
        }
    }
    walk(name, name, new, shown.as_ref(), stored)
}

/// One stored server.
#[derive(Clone)]
pub struct Stored {
    pub name: String,
    pub kind: String,
    pub disabled: bool,
    /// The entry, opened; `Err` when it does not open (another key).
    pub entry: Result<Value, String>,
    pub status: String,
    pub error: Option<String>,
    pub tools: Value,
    pub checked_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// What a sealed entry is bound to: the install's servers (`mcp`) or one
/// project's (`mcp:<project>`, shared mode).
fn label() -> String {
    let project = crate::settings::scope_project();
    if project.is_nil() {
        "mcp".into()
    } else {
        format!("mcp:{project}")
    }
}

fn seal(tenant: Uuid, name: &str, entry: &Value) -> Result<Vec<u8>, String> {
    let key = crate::connections::secrets_key(true)?;
    crate::connections::seal_with(&key, tenant, &label(), name, &entry.to_string())
}

fn open(tenant: Uuid, name: &str, sealed: &[u8]) -> Result<Value, String> {
    let key = crate::connections::secrets_key(false)?;
    crate::connections::open_with(&key, tenant, &label(), name, sealed)
        .and_then(|s| serde_json::from_str(&s).ok())
        .ok_or_else(|| {
            "sealed with another key (KORESTRA_SECRETS_KEY or secrets.key changed): save it again"
                .to_string()
        })
}

/// The local install's servers (the nil project) copied to `project`,
/// re-sealed for it — the local→shared cutover.
/// A name the
/// project already has is left alone; an entry that does not open is not
/// copied. Returns the names copied.
pub async fn copy_install_to(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<String>, String> {
    type Row = (String, i32, String, bool, Vec<u8>, Value);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT name, position, kind, disabled, sealed, tools FROM mcp_servers
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY position, name",
    )
    .bind(tenant)
    .bind(Uuid::nil())
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let key = crate::connections::secrets_key(true)?;
    let mut copied = Vec::new();
    for (name, position, kind, disabled, sealed, tools) in rows {
        let Some(entry) = crate::connections::open_with(&key, tenant, "mcp", &name, &sealed) else {
            continue;
        };
        let resealed =
            crate::connections::seal_with(&key, tenant, &format!("mcp:{project}"), &name, &entry)?;
        let done = sqlx::query(
            "INSERT INTO mcp_servers (tenant_id, name, position, kind, disabled, sealed, status,
                                      error, tools, checked_at, updated_at, project_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, $8, NULL, NOW(), $9)
             ON CONFLICT (tenant_id, project_id, name) DO NOTHING",
        )
        .bind(tenant)
        .bind(&name)
        .bind(position)
        .bind(kind)
        .bind(disabled)
        .bind(resealed)
        .bind(if disabled { "disabled" } else { "unknown" })
        .bind(tools)
        .bind(project)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected();
        if done > 0 {
            copied.push(name);
        }
    }
    Ok(copied)
}

/// Every stored server of a tenant, in the owner's order.
pub async fn load(pool: &PgPool, tenant: Uuid) -> Result<Vec<Stored>, sqlx::Error> {
    type Row = (
        String,
        String,
        bool,
        Vec<u8>,
        String,
        Option<String>,
        Value,
        Option<chrono::DateTime<chrono::Utc>>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT name, kind, disabled, sealed, status, error, tools, checked_at
           FROM mcp_servers WHERE tenant_id = $1 AND project_id = $2 ORDER BY position, name",
    )
    .bind(tenant)
    .bind(crate::settings::scope_project())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(name, kind, disabled, sealed, status, error, tools, checked_at)| Stored {
                entry: open(tenant, &name, &sealed),
                name,
                kind,
                disabled,
                status,
                error,
                tools,
                checked_at,
            },
        )
        .collect())
}

/// JSON view of one stored server, shared across MCP server scopes.
pub fn server_view(s: &Stored) -> Value {
    let allow = s
        .entry
        .as_ref()
        .ok()
        .and_then(|e| always_allow_of(&s.name, e).ok())
        .unwrap_or_default();
    json!({
        "name": s.name,
        "kind": s.kind,
        "disabled": s.disabled,
        "status": s.status,
        "error": match &s.entry {
            Err(e) => Some(e.clone()),
            Ok(_) => s.error.clone(),
        },
        "tools": s.tools,
        "checked_at": s.checked_at,
        "always_allow_all": allow.all,
        "always_allow_tools": allow.tools,
    })
}

/// The configuration as shown: `{"mcpServers": {name: entry with secrets
/// hidden}}`, and each server's state and tools.
pub async fn shown(pool: &PgPool, tenant: Uuid) -> Result<Value, sqlx::Error> {
    let stored = load(pool, tenant).await?;
    let mut config = serde_json::Map::new();
    let mut servers = Vec::new();
    for s in &stored {
        if let Ok(e) = &s.entry {
            config.insert(s.name.clone(), masked(e));
        }
        servers.push(server_view(s));
    }
    Ok(json!({
        "config": {"mcpServers": config},
        "servers": servers,
        "hidden": HIDDEN,
    }))
}

/// Replace the configuration. Returns the names whose entry changed or that
/// were removed (their running connections are stopped by the caller).
pub async fn save(pool: &PgPool, tenant: Uuid, config: &Value) -> Result<Vec<String>, String> {
    let new = servers_of(config)?;
    // Shared mode: two machine guards
    // — a project whose execution place takes command servers runs them there.
    if crate::settings::in_project_scope() {
        let elsewhere = crate::exec_place::for_scope(pool, crate::exec_place::Work::McpServer)
            .await
            .is_some();
        for (name, entry) in &new {
            match kind_of(name, entry)? {
                "stdio" if !elsewhere && !crate::settings::command_mcp_allowed() => {
                    return Err(format!("{name}: {}", no_command_servers()))
                }
                "stdio" => {}
                _ if !crate::settings::private_addresses_allowed() => {
                    if let Some(url) = entry["url"]
                        .as_str()
                        .and_then(|u| reqwest::Url::parse(u.trim()).ok())
                    {
                        crate::web_fetch::check_public_url(&url)
                            .await
                            .map_err(|e| format!("{name}: {e}"))?;
                    }
                }
                _ => {}
            }
        }
    }
    let project = crate::settings::scope_project();
    let stored = load(pool, tenant).await.map_err(|e| e.to_string())?;
    let old: HashMap<String, Value> = stored
        .iter()
        .filter_map(|s| s.entry.clone().ok().map(|e| (s.name.clone(), e)))
        .collect();
    let mut rows = Vec::new();
    for (position, (name, entry)) in new.iter().enumerate() {
        let entry = unmasked(name, entry, old.get(name))?;
        let kind = kind_of(name, &entry)?;
        let disabled = entry["disabled"].as_bool().unwrap_or(false);
        let sealed = seal(tenant, name, &entry)?;
        let changed = connection_changed(old.get(name), &entry);
        rows.push((
            name.clone(),
            position as i32,
            kind,
            disabled,
            sealed,
            changed,
        ));
    }
    let mut changed: Vec<String> = stored
        .iter()
        .map(|s| s.name.clone())
        .filter(|n| !new.iter().any(|(m, _)| m == n))
        .collect();
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let keep: Vec<String> = new.iter().map(|(n, _)| n.clone()).collect();
    sqlx::query(
        "DELETE FROM mcp_servers WHERE tenant_id = $1 AND project_id = $3 AND NOT (name = ANY ($2))",
    )
    .bind(tenant)
    .bind(&keep)
    .bind(project)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    for (name, position, kind, disabled, sealed, was_changed) in rows {
        if was_changed {
            changed.push(name.clone());
        }
        sqlx::query(
            "INSERT INTO mcp_servers (tenant_id, name, position, kind, disabled, sealed, status,
                                      error, tools, checked_at, updated_at, project_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, '[]'::jsonb, NULL, NOW(), $9)
             ON CONFLICT (tenant_id, project_id, name) DO UPDATE SET
               position = EXCLUDED.position, kind = EXCLUDED.kind,
               disabled = EXCLUDED.disabled, sealed = EXCLUDED.sealed,
               status = CASE WHEN $8 THEN EXCLUDED.status ELSE mcp_servers.status END,
               error = CASE WHEN $8 THEN NULL ELSE mcp_servers.error END,
               tools = CASE WHEN $8 THEN '[]'::jsonb ELSE mcp_servers.tools END,
               checked_at = CASE WHEN $8 THEN NULL ELSE mcp_servers.checked_at END,
               updated_at = NOW()",
        )
        .bind(tenant)
        .bind(&name)
        .bind(position)
        .bind(kind)
        .bind(disabled)
        .bind(sealed)
        .bind(if disabled { "disabled" } else { "unknown" })
        .bind(was_changed)
        .bind(project)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(changed)
}

/// Said when a command server has nowhere to run: where people sign in,
/// with no other place for it and commands not allowed on the server
/// ([`crate::exec_place::ExecutionPlace::command_servers_refused`]).
pub fn no_command_servers() -> String {
    crate::exec_place::installed()
        .command_servers_refused()
        .to_string()
}

/// How a server is reached: from this process, or — a command server the
/// execution place takes — at that place.
pub enum Conn {
    Local(Connection),
    /// At another place, under its key there.
    Elsewhere {
        remote: Arc<dyn crate::exec_place::Remote>,
        name: String,
        entry: Value,
    },
}

impl Conn {
    pub async fn call_tool(&self, tool: &str, arguments: Value) -> Result<ToolResult, McpError> {
        match self {
            Conn::Local(c) => c.call_tool(tool, arguments).await,
            Conn::Elsewhere {
                remote,
                name,
                entry,
            } => remote
                .mcp_call(name, entry, tool, arguments)
                .await
                .map_err(McpError::Transport),
        }
    }

    /// The other place keeps (and restarts) the process itself.
    pub fn alive(&self) -> bool {
        match self {
            Conn::Local(c) => c.alive(),
            Conn::Elsewhere { .. } => true,
        }
    }

    pub async fn close(&self) {
        if let Conn::Local(c) = self {
            c.close().await;
        }
    }

    pub fn is_elsewhere(&self) -> bool {
        matches!(self, Conn::Elsewhere { .. })
    }
}

/// A connected server and the tools it listed.
pub struct Live {
    hash: String,
    pub conn: Arc<Conn>,
    pub tools: Vec<ToolInfo>,
    pub always_allow: AlwaysAllow,
}

#[derive(Default)]
struct Slot {
    live: Option<Arc<Live>>,
    /// The entry that last failed, when, and why.
    failed: Option<(String, Instant, String)>,
}

type Slots = std::sync::Mutex<HashMap<(Uuid, Uuid, String), Arc<tokio::sync::Mutex<Slot>>>>;

fn slots() -> &'static Slots {
    static SLOTS: std::sync::OnceLock<Slots> = std::sync::OnceLock::new();
    SLOTS.get_or_init(Default::default)
}

fn slot_in(tenant: Uuid, project: Uuid, name: &str) -> Arc<tokio::sync::Mutex<Slot>> {
    slots()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry((tenant, project, name.to_string()))
        .or_default()
        .clone()
}

fn slot(tenant: Uuid, name: &str) -> Arc<tokio::sync::Mutex<Slot>> {
    slot_in(tenant, crate::settings::scope_project(), name)
}

fn hash_of(entry: &Value) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(entry.to_string().as_bytes()))
}

/// Stop a server's running connection (its entry changed or was removed).
pub async fn stop(tenant: Uuid, name: &str) {
    stop_in(tenant, crate::settings::scope_project(), name).await;
}

/// Stop a server's running connection in a specific project scope (or `Uuid::nil()`).
pub async fn stop_in(tenant: Uuid, project: Uuid, key: &str) {
    let s = slot_in(tenant, project, key);
    let mut g = s.lock().await;
    if let Some(live) = g.live.take() {
        live.conn.close().await;
    }
    g.failed = None;
}

/// Stop every cached connection in `(tenant, project)` whose key starts with
/// `prefix` and ends with `suffix`.
pub async fn stop_matching(tenant: Uuid, project: Uuid, prefix: &str, suffix: &str) {
    let matched: Vec<Arc<tokio::sync::Mutex<Slot>>> = slots()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|((t, p, k), _)| {
            *t == tenant && *p == project && k.starts_with(prefix) && k.ends_with(suffix)
        })
        .map(|(_, s)| s.clone())
        .collect();
    for s in matched {
        let mut g = s.lock().await;
        if let Some(live) = g.live.take() {
            live.conn.close().await;
        }
        g.failed = None;
    }
}

/// Tool summary JSON stored alongside a server's status.
pub fn tool_summary_json(live: &Live) -> Value {
    Value::Array(
        live.tools
            .iter()
            .map(|t| {
                // What the Tools page shows of it.
                json!({
                    "name": t.name,
                    "description": crate::chat::truncate_chars(&t.description, 2_000),
                    "arguments": arguments_of(&t.input_schema),
                    "read_only": t.read_only == Some(true)
                })
            })
            .collect(),
    )
}

async fn record(pool: &PgPool, tenant: Uuid, name: &str, result: &Result<Arc<Live>, String>) {
    let (status, error, tools) = match result {
        Ok(live) => ("connected", None, tool_summary_json(live)),
        Err(e) => ("failed", Some(e.clone()), json!([])),
    };
    let _ = sqlx::query(
        "UPDATE mcp_servers SET status = $3, error = $4,
                tools = CASE WHEN $3 = 'connected' THEN $5 ELSE tools END, checked_at = NOW()
          WHERE tenant_id = $1 AND name = $2 AND project_id = $6",
    )
    .bind(tenant)
    .bind(name)
    .bind(status)
    .bind(error)
    .bind(tools)
    .bind(crate::settings::scope_project())
    .execute(pool)
    .await;
}

/// A running connection to `name`, started (or restarted after its entry
/// changed or it stopped) when needed. A server that failed recently is
/// not tried again unless `now`.
pub async fn connected(
    pool: &PgPool,
    tenant: Uuid,
    name: &str,
    entry: &Value,
    now: bool,
) -> Result<Arc<Live>, String> {
    // A command server the execution place takes runs there, never here.
    let command = kind_of(name, entry).ok() == Some("stdio");
    let elsewhere = if command {
        crate::exec_place::for_scope(pool, crate::exec_place::Work::McpServer).await
    } else {
        None
    };
    connect(
        pool,
        tenant,
        name,
        entry,
        now,
        Placement {
            key: name.to_string(),
            remote: elsewhere,
            here_allowed: crate::settings::command_mcp_allowed(),
            record: true,
            scope_project: None,
        },
    )
    .await
}

/// Where a server is started and what is remembered of it.
pub struct Placement {
    /// Its slot here and its name at another place: the server's own name, or
    /// `agent.<agent id>.<name>` for a custom agent's.
    pub key: String,
    /// The other place it runs at, when it runs a command and one takes it.
    pub remote: Option<Arc<dyn crate::exec_place::Remote>>,
    /// Whether a command server may run in this process.
    pub here_allowed: bool,
    /// Whether its state is written on `mcp_servers` (the project's servers).
    pub record: bool,
    /// Explicit project UUID for the in-memory connection slot; `None` uses
    /// `crate::settings::scope_project()`.
    pub scope_project: Option<Uuid>,
}

/// A custom agent's server: its command
/// runs where the agent's commands run.
pub async fn connected_for_agent(
    pool: &PgPool,
    tenant: Uuid,
    agent: Uuid,
    name: &str,
    entry: &Value,
    place: &crate::custom_agents::Place,
) -> Result<Arc<Live>, String> {
    let command = kind_of(name, entry)? == "stdio";
    let (elsewhere, here_allowed) = match place {
        _ if !command => (None, false),
        crate::custom_agents::Place::Here => (None, true),
        crate::custom_agents::Place::Elsewhere(remote) => (Some(remote.clone()), false),
        crate::custom_agents::Place::Nowhere(_) => (None, false),
    };
    // A place that keeps a server per place gets its own copy of it.
    let key = match elsewhere.as_ref().and_then(|r| r.distinct()) {
        Some(distinct) => format!("agent.{agent}.{distinct}.{name}"),
        None => format!("agent.{agent}.{name}"),
    };
    connect(
        pool,
        tenant,
        name,
        entry,
        false,
        Placement {
            key,
            remote: elsewhere,
            here_allowed,
            record: false,
            scope_project: None,
        },
    )
    .await
}

pub async fn connect(
    pool: &PgPool,
    tenant: Uuid,
    name: &str,
    entry: &Value,
    now: bool,
    place: Placement,
) -> Result<Arc<Live>, String> {
    let always_allow = always_allow_of(name, entry)?;
    let hash = hash_of(&connection_entry(entry));
    let command = kind_of(name, entry).ok() == Some("stdio");
    let elsewhere = place.remote.clone();
    let s = match place.scope_project {
        Some(project) => slot_in(tenant, project, &place.key),
        None => slot(tenant, &place.key),
    };
    let mut g = s.lock().await;
    if let Some(live) = &g.live {
        if live.hash == hash && live.conn.alive() && live.conn.is_elsewhere() == elsewhere.is_some()
        {
            if live.always_allow == always_allow {
                return Ok(live.clone());
            }
            let updated = Arc::new(Live {
                hash,
                conn: live.conn.clone(),
                tools: live.tools.clone(),
                always_allow,
            });
            g.live = Some(updated.clone());
            return Ok(updated);
        }
    }
    if let Some((h, at, why)) = &g.failed {
        if !now && *h == hash && at.elapsed() < RETRY_AFTER {
            return Err(why.clone());
        }
    }
    if let Some(old) = g.live.take() {
        old.conn.close().await;
    }
    if command && elsewhere.is_none() && !place.here_allowed {
        let refused = Err(no_command_servers());
        if place.record {
            record(pool, tenant, name, &refused).await;
        }
        return refused;
    }
    let bound = match &elsewhere {
        Some(remote) => remote.start_timeout() + Duration::from_secs(5),
        None => START_TIMEOUT,
    };
    let started = async {
        if let Some(remote) = elsewhere.clone() {
            let tools = remote.mcp_tools(&place.key, entry).await?;
            return Ok::<_, String>(Arc::new(Live {
                hash: hash.clone(),
                conn: Arc::new(Conn::Elsewhere {
                    remote,
                    name: place.key.clone(),
                    entry: entry.clone(),
                }),
                tools,
                always_allow: always_allow.clone(),
            }));
        }
        let dns_resolver = if !command
            && crate::settings::in_project_scope()
            && !crate::settings::private_addresses_allowed()
        {
            Some(korestra_exec::web::guarded_resolver(false))
        } else {
            None
        };
        let conn = Connection::open(spec_of_with_dns(entry, dns_resolver)?)
            .await
            .map_err(|e| e.to_string())?;
        let tools = conn.list_tools().await.map_err(|e| e.to_string())?;
        Ok::<_, String>(Arc::new(Live {
            hash: hash.clone(),
            conn: Arc::new(Conn::Local(conn)),
            tools,
            always_allow: always_allow.clone(),
        }))
    };
    let result = match tokio::time::timeout(bound, started).await {
        Ok(r) => r,
        Err(_) => Err(format!(
            "it did not start and list its tools within {} s",
            bound.as_secs()
        )),
    };
    // Never a secret in what is kept or shown.
    let result = result.map_err(|e| crate::distill::withhold_secret_lines(&e).0);
    match &result {
        Ok(live) => {
            g.live = Some(live.clone());
            g.failed = None;
        }
        // Nobody at the other place answers: asked again as soon as it does.
        Err(e) if elsewhere.as_ref().is_some_and(|r| r.unreachable(e)) => {}
        Err(e) => {
            g.failed = Some((hash, Instant::now(), e.clone()));
            eprintln!("mcp server {name}: {e}");
        }
    }
    if place.record {
        record(pool, tenant, name, &result).await;
    }
    result
}

/// The MCP tools of one chat turn or agent run.
#[derive(Default)]
pub struct Toolbox {
    pub servers: Vec<(String, Arc<Live>)>,
    /// Servers that could not be reached, and why.
    pub unavailable: Vec<(String, String)>,
}

impl Toolbox {
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty() && self.unavailable.is_empty()
    }

    /// The server and tool a model's tool name names, if this toolbox has it.
    pub fn find(&self, tool: &str) -> Option<(&str, &Arc<Live>, &ToolInfo)> {
        let rest = tool.strip_prefix("mcp__")?;
        let (server, name) = rest.split_once("__")?;
        let (server, live) = self.servers.iter().find(|(n, _)| n == server)?;
        let info = live.tools.iter().find(|t| t.name == name)?;
        Some((server.as_str(), live, info))
    }
}

/// Whether any server is configured and not disabled.
pub async fn any_enabled(pool: &PgPool, tenant: Uuid) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM mcp_servers WHERE tenant_id = $1 AND project_id = $2 AND NOT disabled)",
    )
    .bind(tenant)
    .bind(crate::settings::scope_project())
    .fetch_one(pool)
    .await
    .unwrap_or(false)
}

/// Every enabled server of the tenant, connected (in parallel); `None` when
/// none is configured.
pub async fn toolbox(pool: &PgPool, tenant: Uuid) -> Option<Toolbox> {
    let stored = load(pool, tenant).await.ok()?;
    let enabled: Vec<Stored> = stored.into_iter().filter(|s| !s.disabled).collect();
    if enabled.is_empty() {
        return None;
    }
    let tasks = enabled.into_iter().map(|s| async move {
        let result = match &s.entry {
            Ok(entry) => connected(pool, tenant, &s.name, entry, false).await,
            Err(e) => Err(e.clone()),
        };
        (s.name, result)
    });
    let mut out = Toolbox::default();
    for (name, result) in futures_util::future::join_all(tasks).await {
        match result {
            Ok(live) => out.servers.push((name, live)),
            Err(e) => out.unavailable.push((name, e)),
        }
    }
    Some(out)
}

/// Connect every enabled server now, in the background (after a save).
pub fn warm_up(pool: PgPool, tenant: Uuid) {
    crate::settings::spawn(async move {
        let _ = toolbox(&pool, tenant).await;
    });
}

/// Context passed when resolving which MCP servers a chat or custom-agent turn uses.
pub struct TurnMcpContext<'a> {
    pub pool: &'a PgPool,
    pub tenant: Uuid,
    pub project: Uuid,
    pub principal: Uuid,
    /// Whether sign-in is active on this server.
    pub shared: bool,
    /// Custom agent tags when running a custom agent; `None` for plain chat.
    pub agent_tags: Option<&'a [String]>,
    /// Execution place chosen for this turn, if any.
    pub picked: Option<&'a dyn crate::exec_place::Pick>,
}

/// Supplies MCP servers for a chat or custom-agent turn. When none is
/// installed, turns use the project's configured MCP servers.
#[async_trait::async_trait]
pub trait TurnMcpProvider: Send + Sync {
    async fn any_enabled(&self, ctx: &TurnMcpContext<'_>) -> bool;
    async fn toolbox(&self, ctx: &TurnMcpContext<'_>) -> Option<Toolbox>;
    /// Persist an always-allow grant from a live approval (`tool = None` means
    /// all operations from `server`). Returns `Ok(true)` if persisted.
    async fn grant_always_allow(
        &self,
        ctx: &TurnMcpContext<'_>,
        server: &str,
        tool: Option<&str>,
    ) -> Result<bool, String> {
        grant_always_allow(ctx.pool, ctx.tenant, server, tool).await
    }
    /// Remote execution target for testing a command MCP server when no
    /// project scope is active.
    async fn test_remote(
        &self,
        _pool: &PgPool,
        _tenant: Uuid,
        _principal: Uuid,
    ) -> Option<Arc<dyn crate::exec_place::Remote>> {
        None
    }
    /// Stored MCP servers whose tools appear on the Tools screen and may be
    /// toggled by tool switches for `principal` in `project`.
    async fn tools_catalog(
        &self,
        pool: &PgPool,
        tenant: Uuid,
        _project: Uuid,
        _principal: Uuid,
        _shared: bool,
    ) -> Vec<Stored> {
        load(pool, tenant).await.unwrap_or_default()
    }
}

static TURN_MCP: std::sync::RwLock<Option<Arc<dyn TurnMcpProvider>>> = std::sync::RwLock::new(None);

/// Install the turn MCP server provider. Done once at start.
pub fn set_turn_mcp(provider: Arc<dyn TurnMcpProvider>) {
    if let Ok(mut g) = TURN_MCP.write() {
        *g = Some(provider);
    }
}

fn turn_mcp_provider() -> Option<Arc<dyn TurnMcpProvider>> {
    TURN_MCP.read().ok().and_then(|g| g.clone())
}

/// Whether the turn has any enabled MCP servers to connect.
pub async fn any_enabled_for_turn(ctx: &TurnMcpContext<'_>) -> bool {
    if let Some(p) = turn_mcp_provider() {
        return p.any_enabled(ctx).await;
    }
    any_enabled(ctx.pool, ctx.tenant).await
}

/// Connect the base MCP servers for a chat or custom-agent turn.
pub async fn toolbox_for_turn(ctx: &TurnMcpContext<'_>) -> Option<Toolbox> {
    if let Some(p) = turn_mcp_provider() {
        return p.toolbox(ctx).await;
    }
    toolbox(ctx.pool, ctx.tenant).await
}

/// Persist an always-allow grant for a server in the current turn's scope.
pub async fn grant_always_allow_for_turn(
    ctx: &TurnMcpContext<'_>,
    server: &str,
    tool: Option<&str>,
) -> Result<bool, String> {
    if let Some(p) = turn_mcp_provider() {
        return p.grant_always_allow(ctx, server, tool).await;
    }
    grant_always_allow(ctx.pool, ctx.tenant, server, tool).await
}

/// Remote execution target for testing a command MCP server outside a project scope.
pub async fn test_remote_for(
    pool: &PgPool,
    tenant: Uuid,
    principal: Uuid,
) -> Option<Arc<dyn crate::exec_place::Remote>> {
    if let Some(p) = turn_mcp_provider() {
        return p.test_remote(pool, tenant, principal).await;
    }
    None
}

/// Stored MCP servers whose tools appear on the Tools screen and may be
/// toggled by tool switches for `principal` in `project`.
pub async fn tools_catalog_for(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    principal: Uuid,
    shared: bool,
) -> Vec<Stored> {
    if let Some(p) = turn_mcp_provider() {
        return p
            .tools_catalog(pool, tenant, project, principal, shared)
            .await;
    }
    load(pool, tenant).await.unwrap_or_default()
}

/// Update `alwaysAllow` on one stored server in `mcp_servers` without
/// restarting its connection or clearing its discovered tools.
pub async fn update_always_allow(
    pool: &PgPool,
    tenant: Uuid,
    name: &str,
    allow: &AlwaysAllow,
) -> Result<bool, String> {
    let allow = allow.clone().normalized()?;
    let project = crate::settings::scope_project();
    let row: Option<(Vec<u8>,)> = sqlx::query_as(
        "SELECT sealed FROM mcp_servers WHERE tenant_id = $1 AND project_id = $2 AND name = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(name)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some((sealed,)) = row else {
        return Ok(false);
    };
    let mut entry = open(tenant, name, &sealed)?;
    set_always_allow(&mut entry, &allow);
    let resealed = seal(tenant, name, &entry)?;
    sqlx::query(
        "UPDATE mcp_servers SET sealed = $4, updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND name = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(name)
    .bind(resealed)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(true)
}

/// Merge a new always-allow grant (`tool = None` for all operations on `name`,
/// `Some(t)` for one tool) into `mcp_servers`. Returns `Ok(true)` if found.
pub async fn grant_always_allow(
    pool: &PgPool,
    tenant: Uuid,
    name: &str,
    tool: Option<&str>,
) -> Result<bool, String> {
    let project = crate::settings::scope_project();
    let row: Option<(Vec<u8>,)> = sqlx::query_as(
        "SELECT sealed FROM mcp_servers WHERE tenant_id = $1 AND project_id = $2 AND name = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(name)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some((sealed,)) = row else {
        return Ok(false);
    };
    let mut entry = open(tenant, name, &sealed)?;
    let mut allow = always_allow_of(name, &entry)?;
    match tool {
        None => {
            allow.all = true;
            allow.tools.clear();
        }
        Some(t) if !allow.all => {
            allow.tools.insert(t.to_string());
        }
        Some(_) => {}
    }
    set_always_allow(&mut entry, &allow);
    let resealed = seal(tenant, name, &entry)?;
    sqlx::query(
        "UPDATE mcp_servers SET sealed = $4, updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND name = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(name)
    .bind(resealed)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// Who may see (`write` false) or change a project's MCP servers and tool
/// switches: local mode, the owner of the install; shared mode, a member of
/// the project named by `?project=` (its project admin to change them).
pub(crate) async fn require_project_tools(
    state: &AppState,
    caller: &Caller,
) -> Result<Uuid, ApiError> {
    if state.shared.is_none() {
        return crate::connections::require_owner(state, caller).await;
    }
    let Some(project) = crate::settings::current_project() else {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "project_needed",
                "detail": "MCP servers and tools belong to a project in shared mode: add ?project=<id>"
            })),
        ));
    };
    // Reading them too: a member sees none of a project's configuration.
    state
        .authorize(
            caller,
            Some(korestra_domain::ProjectId::from_uuid(project)),
            korestra_domain::authz::Action::ManageProjectSettings,
        )
        .await?;
    Ok(*caller.context.tenant_id.as_uuid())
}

/// `GET /api/v1/mcp-servers`
pub async fn list(State(state): State<AppState>, caller: Caller) -> Result<Json<Value>, ApiError> {
    let tenant = require_project_tools(&state, &caller).await?;
    let pool = crate::connections::pool(&state)?;
    shown(pool, tenant)
        .await
        .map(Json)
        .map_err(|e| crate::connections::internal(e.to_string()))
}

/// `PUT /api/v1/mcp-servers` — the whole configuration.
pub async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Json(config): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let tenant = require_project_tools(&state, &caller).await?;
    let pool = crate::connections::pool(&state)?;
    let changed = save(pool, tenant, &config).await.map_err(|e| {
        (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": e})),
        )
    })?;
    for name in &changed {
        stop(tenant, name).await;
    }
    warm_up(pool.clone(), tenant);
    shown(pool, tenant)
        .await
        .map(Json)
        .map_err(|e| crate::connections::internal(e.to_string()))
}

/// `PUT /api/v1/mcp-servers/{name}/always-allow` — update which non-read-only
/// tools of `name` run without asking (`{"all": bool, "tools": [...]}`).
pub async fn set_always_allow_route(
    State(state): State<AppState>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<AlwaysAllow>,
) -> Result<Json<Value>, ApiError> {
    let tenant = require_project_tools(&state, &caller).await?;
    let pool = crate::connections::pool(&state)?;
    let found = update_always_allow(pool, tenant, &name, &body)
        .await
        .map_err(|e| {
            (
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": e})),
            )
        })?;
    if !found {
        return Err((
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"error": format!("no MCP server named {name:?}")})),
        ));
    }
    shown(pool, tenant)
        .await
        .map(Json)
        .map_err(|e| crate::connections::internal(e.to_string()))
}

/// `POST /api/v1/mcp-servers/{name}/test` — connect now and list its tools.
pub async fn test(
    State(state): State<AppState>,
    caller: Caller,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let tenant = require_project_tools(&state, &caller).await?;
    let pool = crate::connections::pool(&state)?;
    let stored = load(pool, tenant)
        .await
        .map_err(|e| crate::connections::internal(e.to_string()))?;
    let Some(s) = stored.into_iter().find(|s| s.name == name) else {
        return Err((
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"error": format!("no MCP server named {name:?}")})),
        ));
    };
    let entry = s
        .entry
        .map_err(|e| (axum::http::StatusCode::CONFLICT, Json(json!({"error": e}))))?;
    Ok(Json(
        match connected(pool, tenant, &name, &entry, true).await {
            Ok(live) => json!({"ok": true, "tools": live.tools.iter().map(|t| json!({
            "name": t.name, "read_only": t.read_only == Some(true),
            "description": crate::chat::truncate_chars(&t.description, 300)})).collect::<Vec<_>>()}),
            Err(e) => json!({"ok": false, "error": e}),
        },
    ))
}

/// The per-project source kept MCP results are revisions of.
pub fn mcp_source_id(project: Uuid) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(format!("{}-mcp-source\x1f", korestra_domain::stored::label()).as_bytes());
    h.update(project.as_bytes());
    let digest = h.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Create the project's "MCP servers" source if it is not there yet.
pub async fn ensure_mcp_source(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Uuid, sqlx::Error> {
    let source = mcp_source_id(project);
    sqlx::query(
        r#"
        INSERT INTO sources (tenant_id, project_id, id, provider, name, account, config,
                             visibility, created_at, updated_at)
        VALUES ($1, $2, $3, 'mcp', 'MCP servers', '', '{"kind":"mcp"}'::jsonb,
                CASE WHEN EXISTS (SELECT 1 FROM tenants WHERE id = $1 AND mode = 'shared')
                     THEN 'shared' ELSE 'personal' END,
                NOW(), NOW())
        ON CONFLICT (tenant_id, project_id, id) DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(source)
    .execute(pool)
    .await?;
    Ok(source)
}

/// A tool's arguments as the model is shown them, from its input schema:
/// `{"name": "type, required"}`.
pub fn arguments_of(schema: &Value) -> String {
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let props: BTreeMap<String, String> = schema["properties"]
        .as_object()
        .map(|m| {
            m.iter()
                .take(20)
                .map(|(k, v)| {
                    let ty = v["type"]
                        .as_str()
                        .map(String::from)
                        .or_else(|| {
                            v["enum"]
                                .as_array()
                                .map(|_| "one of the listed values".into())
                        })
                        .unwrap_or_else(|| "value".into());
                    let desc = v["description"]
                        .as_str()
                        .map(|d| format!(": {}", crate::chat::truncate_chars(d, 80)))
                        .unwrap_or_default();
                    let req = if required.contains(&k.as_str()) {
                        ", required"
                    } else {
                        ""
                    };
                    (k.clone(), format!("{ty}{req}{desc}"))
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::to_string(&props).unwrap_or_else(|_| "{}".into())
}

/// Shrink an MCP tool's JSON Schema before sending it to a model: drop
/// schema metadata noise (`$schema`, `$id`, `examples`, etc.), cap verbose
/// descriptions and huge enum lists, and bound nesting depth so large servers
/// cannot bloat prompts.
pub fn compact_schema(schema: &Value) -> Value {
    fn walk(v: &Value, depth: usize, in_properties: bool) -> Value {
        const MAX_DEPTH: usize = 8;
        const MAX_DESC: usize = 180;
        const MAX_ENUM: usize = 30;
        match v {
            Value::Object(map) => {
                if depth >= MAX_DEPTH {
                    return match map.get("type").and_then(|t| t.as_str()) {
                        Some(t) => json!({ "type": t }),
                        None => json!({ "type": "object" }),
                    };
                }
                let mut out = serde_json::Map::new();
                for (k, val) in map {
                    if matches!(
                        k.as_str(),
                        "$schema" | "$id" | "examples" | "deprecated" | "readOnly" | "writeOnly"
                    ) {
                        continue;
                    }
                    if in_properties && k == "title" && val.is_string() {
                        continue;
                    }
                    if k == "description" {
                        if let Some(s) = val.as_str() {
                            let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
                            if !flat.is_empty() {
                                out.insert(
                                    k.clone(),
                                    json!(crate::chat::truncate_chars(&flat, MAX_DESC)),
                                );
                            }
                        }
                        continue;
                    }
                    if k == "enum" {
                        if let Some(arr) = val.as_array() {
                            if arr.len() > MAX_ENUM {
                                let sample: Vec<String> = arr
                                    .iter()
                                    .take(8)
                                    .map(|x| {
                                        x.as_str()
                                            .map(String::from)
                                            .unwrap_or_else(|| x.to_string())
                                    })
                                    .collect();
                                out.insert(
                                    "description".into(),
                                    json!(format!(
                                        "one of {} allowed values (e.g. {})",
                                        arr.len(),
                                        sample.join(", ")
                                    )),
                                );
                                continue;
                            }
                        }
                    }
                    let next = if k == "properties" {
                        match val.as_object() {
                            Some(props) => Value::Object(
                                props
                                    .iter()
                                    .map(|(pk, pv)| (pk.clone(), walk(pv, depth + 1, true)))
                                    .collect(),
                            ),
                            None => walk(val, depth + 1, false),
                        }
                    } else {
                        walk(val, depth + 1, false)
                    };
                    out.insert(k.clone(), next);
                }
                Value::Object(out)
            }
            Value::Array(arr) => {
                if depth >= MAX_DEPTH {
                    return json!([]);
                }
                Value::Array(arr.iter().map(|x| walk(x, depth + 1, false)).collect())
            }
            other => other.clone(),
        }
    }
    walk(schema, 0, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_hidden_and_a_hidden_value_saved_again_keeps_what_is_stored() {
        let stored = json!({
            "command": "npx",
            "args": ["-y", "@acme/server", "--api-key", "sk-live-abcdefghijklmnop123456", "--region=eu"],
            "env": {"ACME_TOKEN": "t0ps3cret"},
        });
        let shown = masked(&stored);
        assert_eq!(shown["env"]["ACME_TOKEN"], HIDDEN);
        assert_eq!(shown["args"][3], HIDDEN, "the value after --api-key");
        assert_eq!(shown["args"][4], "--region=eu");
        assert!(!shown.to_string().contains("t0ps3cret"));
        // Saved back as shown: the stored values stay.
        assert_eq!(unmasked("s", &shown, Some(&stored)).unwrap(), stored);
        // A new value replaces; a placeholder with nothing stored is refused.
        let mut edited = shown.clone();
        edited["env"]["ACME_TOKEN"] = json!("new-value");
        assert_eq!(
            unmasked("s", &edited, Some(&stored)).unwrap()["env"]["ACME_TOKEN"],
            "new-value"
        );
        edited["env"]["OTHER"] = json!(HIDDEN);
        assert!(unmasked("s", &edited, Some(&stored)).is_err());

        let remote = json!({"url": "https://mcp.example.com/mcp?apiKey=abc123&x=1",
                            "headers": {"Authorization": "Bearer zzz"}});
        let shown = masked(&remote);
        assert_eq!(shown["headers"]["Authorization"], HIDDEN);
        let url = shown["url"].as_str().unwrap();
        assert!(url.contains("x=1") && !url.contains("abc123"), "{url}");
        assert_eq!(unmasked("r", &shown, Some(&remote)).unwrap(), remote);
    }

    #[test]
    fn a_configuration_is_read_as_other_mcp_hosts_write_it() {
        let config = json!({"mcpServers": {
            "everything": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-everything"]},
            "deepwiki": {"url": "https://mcp.deepwiki.com/mcp"},
            "legacy": {"type": "sse", "url": "https://example.com/sse", "disabled": true},
        }});
        let servers = servers_of(&config).unwrap();
        let kinds: Vec<&str> = servers
            .iter()
            .map(|(n, e)| kind_of(n, e).unwrap())
            .collect();
        assert_eq!(kinds, ["http", "stdio", "sse"], "{servers:?}");
        for bad in [
            json!({"mcpServers": {"a__b": {"command": "x"}}}),
            json!({"mcpServers": {"x": {"command": "x", "url": "https://a"}}}),
            json!({"mcpServers": {"x": {"url": "file:///etc/passwd"}}}),
            json!({"mcpServers": {"x": {"command": "x", "env": {"A": 1}}}}),
            json!({"mcpServers": {"x": {}}}),
        ] {
            assert!(servers_of(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_tools_arguments_are_shown_from_its_schema() {
        let schema = json!({"type": "object", "properties": {
            "query": {"type": "string", "description": "What to look for"},
            "limit": {"type": "integer"}}, "required": ["query"]});
        let shown = arguments_of(&schema);
        assert!(
            shown.contains("\"query\":\"string, required: What to look for\""),
            "{shown}"
        );
        assert!(shown.contains("\"limit\":\"integer\""), "{shown}");
    }

    #[test]
    fn compact_schema_drops_metadata_and_caps_verbose_fields() {
        let huge_enum: Vec<Value> = (0..50).map(|i| json!(format!("val_{i}"))).collect();
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "urn:example:tool",
            "type": "object",
            "examples": [{"query": "foo"}],
            "properties": {
                "query": {
                    "title": "Query",
                    "type": "string",
                    "description": "x ".repeat(200),
                    "examples": ["hello"]
                },
                "kind": {
                    "type": "string",
                    "enum": huge_enum
                }
            },
            "required": ["query"]
        });
        let compact = compact_schema(&schema);
        assert!(compact.get("$schema").is_none());
        assert!(compact.get("$id").is_none());
        assert!(compact.get("examples").is_none());
        let q = &compact["properties"]["query"];
        assert!(q.get("title").is_none());
        assert!(q.get("examples").is_none());
        assert!(q["description"].as_str().unwrap().chars().count() <= 185);
        assert!(compact["properties"]["kind"].get("enum").is_none());
        assert!(compact["properties"]["kind"]["description"]
            .as_str()
            .unwrap()
            .contains("50 allowed values"));
        assert_eq!(compact["required"], json!(["query"]));
    }
}
