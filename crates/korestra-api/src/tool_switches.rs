// SPDX-License-Identifier: Apache-2.0
//! Which tools chat and the project agent are offered.
//!
//! Tenant-wide; no row means on. Only connector tools and the tools of
//! connected MCP servers can be turned off — Korestra's own tools are always on.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::tool_catalog::{self, GROUPS};
use crate::AppState;

/// The tools turned off, by the names models call them.
pub async fn off(pool: &PgPool, tenant: Uuid) -> BTreeSet<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT tool FROM tool_switches WHERE tenant_id = $1 AND project_id = $2 AND NOT enabled",
    )
    .bind(tenant)
    .bind(crate::settings::scope_project())
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect()
}

/// The words a call to a tool that is off gets.
pub fn refusal(tool: &str) -> String {
    format!(
        "{tool} is turned off by the owner (Tools page): it is not available — use another tool, \
         or say what you could not read"
    )
}

/// The MCP servers' tools as they last reported them: server → tool names.
async fn mcp_tools(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    principal: Uuid,
    shared: bool,
) -> Vec<crate::mcp_servers::Stored> {
    crate::mcp_servers::tools_catalog_for(pool, tenant, project, principal, shared).await
}

/// Turn tools on or off. Refuses Korestra's own tools and names no connector or
/// connected server has, and changes nothing then.
pub async fn set(
    pool: &PgPool,
    tenant: Uuid,
    by: Uuid,
    switches: &BTreeMap<String, bool>,
) -> Result<(), String> {
    set_for(
        pool,
        tenant,
        crate::settings::scope_project(),
        by,
        false,
        by,
        switches,
    )
    .await
}

/// Turn tools on or off for the caller's visible MCP servers in `project`.
pub async fn set_for(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    principal: Uuid,
    shared: bool,
    by: Uuid,
    switches: &BTreeMap<String, bool>,
) -> Result<(), String> {
    if switches.is_empty() {
        return Err("switches is empty: {\"switches\": {\"<tool>\": true|false}}".into());
    }
    let servers = mcp_tools(pool, tenant, project, principal, shared).await;
    for name in switches.keys() {
        if let Some(spec) = tool_catalog::spec(name) {
            if !spec.switchable {
                return Err(format!(
                    "{name} is one of {product_name}'s own tools and is always on",
                    product_name = korestra_domain::PRODUCT
                ));
            }
            if spec.name != name {
                return Err(format!("{name} is another name of {}", spec.name));
            }
            continue;
        }
        let known = name
            .strip_prefix("mcp__")
            .and_then(|rest| rest.split_once("__"))
            .is_some_and(|(server, tool)| {
                servers.iter().any(|s| {
                    s.name == server
                        && s.tools
                            .as_array()
                            .is_some_and(|t| t.iter().any(|t| t["name"] == tool))
                })
            });
        if !known {
            return Err(format!(
                "{name} is not a tool of a connector or of a connected MCP server (test the \
                 server on Connectors so {product_name} knows its tools)",
                product_name = korestra_domain::PRODUCT
            ));
        }
    }
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    for (name, on) in switches {
        sqlx::query(
            "INSERT INTO tool_switches (tenant_id, tool, enabled, updated_by, updated_at, project_id)
             VALUES ($1, $2, $3, $4, NOW(), $5)
             ON CONFLICT (tenant_id, project_id, tool)
             DO UPDATE SET enabled = EXCLUDED.enabled, updated_by = EXCLUDED.updated_by,
                           updated_at = NOW()",
        )
        .bind(tenant)
        .bind(name)
        .bind(on)
        .bind(by)
        .bind(crate::settings::scope_project())
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())
}

/// The first sentence of a description, for a list.
fn first_sentence(text: &str) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match one.find(". ") {
        Some(at) if at < 200 => one[..=at].to_string(),
        _ => crate::chat::truncate_chars(&one, 200),
    }
}

/// Every tool, grouped: connectors, then each MCP server, then Korestra's own.
pub async fn view(pool: &PgPool, tenant: Uuid) -> Value {
    view_for(
        pool,
        tenant,
        crate::settings::scope_project(),
        Uuid::nil(),
        false,
    )
    .await
}

/// Every tool visible to `principal` in `project`, grouped by connector and MCP server.
pub async fn view_for(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    principal: Uuid,
    shared: bool,
) -> Value {
    let off = off(pool, tenant).await;
    let mut groups = Vec::new();
    let builtin = |g: &str| {
        tool_catalog::CATALOG
            .iter()
            .filter(|t| t.group == g)
            .map(|t| tool_catalog::view(t, !off.contains(t.name)))
            .collect::<Vec<_>>()
    };
    for (id, label) in GROUPS
        .iter()
        .filter(|(g, _)| !["korestra", "agent"].contains(g))
    {
        groups.push(json!({
            "id": id, "label": label, "kind": "builtin", "connected": true, "note": "",
            "tools": builtin(id),
        }));
    }
    for s in mcp_tools(pool, tenant, project, principal, shared).await {
        let tools: Vec<Value> = s
            .tools
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let name = t["name"].as_str()?;
                let full = format!("mcp__{}__{name}", s.name);
                let description = t["description"].as_str().unwrap_or("");
                let arguments = t["arguments"].as_str().unwrap_or("");
                Some(json!({
                    "name": full,
                    "group": format!("mcp:{}", s.name),
                    "summary": first_sentence(description),
                    "how": description,
                    "params": if arguments.is_empty() { json!([]) } else {
                        json!([{"name": "arguments", "example": arguments, "required": false,
                                "about": "as the server describes them"}])
                    },
                    "switchable": true,
                    "read_only": t["read_only"].as_bool().unwrap_or(false),
                    "used_by": ["chat", "agent"],
                    "enabled": !off.contains(&full),
                }))
            })
            .collect();
        let note = if s.disabled {
            "This server is turned off on Connectors: none of its tools are offered.".to_string()
        } else if tools.is_empty() {
            "No tools known yet: test the server on Connectors.".to_string()
        } else if s.status == "failed" {
            format!(
                "The server did not answer when last tried: {}",
                s.error.clone().unwrap_or_default()
            )
        } else {
            String::new()
        };
        groups.push(json!({
            "id": format!("mcp:{}", s.name), "label": s.name, "kind": "mcp",
            "connected": !s.disabled && s.status != "failed", "note": note, "tools": tools,
        }));
    }
    for (id, label) in GROUPS
        .iter()
        .filter(|(g, _)| ["korestra", "agent"].contains(g))
    {
        groups.push(json!({
            "id": id, "label": label, "kind": "korestra", "connected": true,
            "note": concat!(korestra_domain::product!(), "'s own tools: always on, chat and the agent need them."),
            "tools": builtin(id),
        }));
    }
    let switchable: Vec<&Value> = groups
        .iter()
        .flat_map(|g| g["tools"].as_array().into_iter().flatten())
        .filter(|t| t["switchable"] == true)
        .collect();
    let on = switchable.iter().filter(|t| t["enabled"] == true).count();
    json!({"groups": groups, "on": on, "total": switchable.len()})
}

// ---------------------------------------------------------------------------
// Routes (local mode, beside Connections and MCP servers)
// ---------------------------------------------------------------------------

/// `GET /api/v1/tools`
pub async fn get_tools(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Value>, ApiError> {
    let tenant = crate::mcp_servers::require_project_tools(&state, &caller).await?;
    let pool = crate::connections::pool(&state)?;
    let project = crate::settings::scope_project();
    let principal = *caller.context.principal_id.as_uuid();
    Ok(Json(
        view_for(pool, tenant, project, principal, state.shared.is_some()).await,
    ))
}

#[derive(Debug, Deserialize)]
pub struct Switches {
    pub switches: BTreeMap<String, bool>,
}

/// `PUT /api/v1/tools {"switches": {"<tool>": true|false}}`
pub async fn put_tools(
    State(state): State<AppState>,
    caller: Caller,
    Json(req): Json<Switches>,
) -> Result<Json<Value>, ApiError> {
    let tenant = crate::mcp_servers::require_project_tools(&state, &caller).await?;
    let pool = crate::connections::pool(&state)?;
    let project = crate::settings::scope_project();
    let principal = *caller.context.principal_id.as_uuid();
    let shared = state.shared.is_some();
    set_for(
        pool,
        tenant,
        project,
        principal,
        shared,
        principal,
        &req.switches,
    )
    .await
    .map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "invalid_switch", "detail": e})),
        )
    })?;
    Ok(Json(
        view_for(pool, tenant, project, principal, shared).await,
    ))
}

/// The local install's switches (the nil project) copied to `project` — the
/// local→shared cutover.
/// A tool the project already switched is left alone. Returns
/// the tools copied.
pub async fn copy_install_to(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<String>, String> {
    let copied: Vec<String> = sqlx::query_scalar(
        "INSERT INTO tool_switches (tenant_id, tool, enabled, updated_by, updated_at, project_id)
         SELECT tenant_id, tool, enabled, updated_by, NOW(), $3
           FROM tool_switches WHERE tenant_id = $1 AND project_id = $2
         ON CONFLICT (tenant_id, project_id, tool) DO NOTHING
         RETURNING tool",
    )
    .bind(tenant)
    .bind(Uuid::nil())
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(copied)
}
