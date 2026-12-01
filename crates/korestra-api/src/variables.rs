// SPDX-License-Identifier: Apache-2.0
//! Project variables:
//! set once by a project admin, given to every command of the project —
//! the chat's and every custom agent's (an agent's own variable of the same
//! name wins). Values are sealed; a secret's is never shown again. A local
//! install has one set, under the nil project, like its MCP servers.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

pub const MAX_VARIABLES: usize = 100;
pub const HIDDEN: &str = crate::mcp_servers::HIDDEN;
const SEAL_LABEL: &str = "project-variable";

/// Where a project's variables are kept: the project in shared mode, the
/// install (nil) in local mode.
pub fn key(shared: bool, project: Uuid) -> Uuid {
    if shared {
        project
    } else {
        Uuid::nil()
    }
}

/// The local install's variables (the nil project) copied to `project`,
/// re-sealed for it — the local→shared cutover.
/// A name the
/// project already has is left alone; a value that does not open is not
/// copied. Returns the names copied.
pub async fn copy_install_to(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    by: Uuid,
) -> Result<Vec<String>, String> {
    let install = rows(pool, tenant, Uuid::nil())
        .await
        .map_err(|e| e.to_string())?;
    let mut copied = Vec::new();
    for (position, (name, secret, sealed)) in install.into_iter().enumerate() {
        let sealed = match sealed {
            Some(s) => match open(tenant, Uuid::nil(), &name, &s) {
                Some(v) => Some(seal(tenant, project, &name, &v)?),
                None => continue,
            },
            None => None,
        };
        let done = sqlx::query(
            "INSERT INTO project_variables (tenant_id, project_id, name, position, secret, sealed,
                                            updated_by, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, NOW())
             ON CONFLICT (tenant_id, project_id, name) DO NOTHING",
        )
        .bind(tenant)
        .bind(project)
        .bind(&name)
        .bind(position as i32)
        .bind(secret)
        .bind(sealed)
        .bind(by)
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

/// A project's variables, opened: values and which are secret. A value that
/// does not open (another key) is left out.
#[derive(Debug, Clone, Default)]
pub struct Vars {
    pub values: BTreeMap<String, String>,
    pub secret: BTreeSet<String>,
    /// Names with no value (or one that does not open).
    pub unset: Vec<String>,
}

fn seal(tenant: Uuid, key: Uuid, name: &str, value: &str) -> Result<Vec<u8>, String> {
    let k = crate::connections::secrets_key(true)?;
    crate::connections::seal_with(&k, tenant, SEAL_LABEL, &format!("{key}:{name}"), value)
}

fn open(tenant: Uuid, key: Uuid, name: &str, sealed: &[u8]) -> Option<String> {
    let k = crate::connections::secrets_key(false).ok()?;
    crate::connections::open_with(&k, tenant, SEAL_LABEL, &format!("{key}:{name}"), sealed)
}

type Row = (String, bool, Option<Vec<u8>>);

async fn rows(pool: &PgPool, tenant: Uuid, key: Uuid) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as(
        "SELECT name, secret, sealed FROM project_variables
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY position, name",
    )
    .bind(tenant)
    .bind(key)
    .fetch_all(pool)
    .await
}

/// The variables under `key`, opened.
pub async fn load(pool: &PgPool, tenant: Uuid, key: Uuid) -> Vars {
    let mut out = Vars::default();
    for (name, secret, sealed) in rows(pool, tenant, key).await.unwrap_or_default() {
        match sealed.and_then(|s| open(tenant, key, &name, &s)) {
            Some(v) => {
                if secret {
                    out.secret.insert(name.clone());
                }
                out.values.insert(name, v);
            }
            None => out.unset.push(name),
        }
    }
    out
}

/// Additional command variables supplied for one caller's turn (merged on top
/// of project variables, before a custom agent's own variables).
#[async_trait::async_trait]
pub trait TurnVariablesProvider: Send + Sync {
    async fn load_for(&self, pool: &PgPool, tenant: Uuid, principal: Uuid) -> Vars;
}

static TURN_VARIABLES: std::sync::RwLock<Option<std::sync::Arc<dyn TurnVariablesProvider>>> =
    std::sync::RwLock::new(None);

/// Install the turn variables provider. Done once at start.
pub fn set_turn_variables(provider: std::sync::Arc<dyn TurnVariablesProvider>) {
    if let Ok(mut g) = TURN_VARIABLES.write() {
        *g = Some(provider);
    }
}

fn turn_variables_provider() -> Option<std::sync::Arc<dyn TurnVariablesProvider>> {
    TURN_VARIABLES.read().ok().and_then(|g| g.clone())
}

/// Project variables for a turn, merged with any caller-scoped variables
/// supplied by the installed [`TurnVariablesProvider`] (caller variables win
/// on name collision).
pub async fn load_for_turn(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    principal: Option<Uuid>,
    shared: bool,
) -> Vars {
    let mut out = load(pool, tenant, key(shared, project)).await;
    if shared {
        if let (Some(p), Some(provider)) = (principal, turn_variables_provider()) {
            let extra = provider.load_for(pool, tenant, p).await;
            for (name, value) in extra.values {
                if extra.secret.contains(&name) {
                    out.secret.insert(name.clone());
                } else {
                    out.secret.remove(&name);
                }
                out.values.insert(name, value);
            }
        }
    }
    out
}

#[derive(Debug, Deserialize)]
pub struct VariableBody {
    pub name: String,
    #[serde(default = "yes")]
    pub secret: bool,
    /// `None` or the hidden marker: keep what is stored; `""`: no value.
    #[serde(default)]
    pub value: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct VariablesBody {
    pub variables: Vec<VariableBody>,
}

fn invalid(detail: impl Into<String>) -> ApiError {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"error": "invalid_variables", "detail": detail.into()})),
    )
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "internal", "detail": e.to_string()})),
    )
}

/// Replace the variables under `key` with `body` (values kept where the
/// hidden marker or nothing is sent back).
pub async fn save(
    pool: &PgPool,
    tenant: Uuid,
    key: Uuid,
    by: Uuid,
    body: &[VariableBody],
) -> Result<(), ApiError> {
    if body.len() > MAX_VARIABLES {
        return Err(invalid(format!("at most {MAX_VARIABLES} variables")));
    }
    let stored: BTreeMap<String, Option<Vec<u8>>> = rows(pool, tenant, key)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|(n, _, s)| (n, s))
        .collect();
    let mut seen = BTreeSet::new();
    let mut new_rows = Vec::new();
    for (position, v) in body.iter().enumerate() {
        let name = v.name.trim().to_string();
        if !crate::custom_agents::valid_variable(&name) {
            return Err(invalid(crate::custom_agents::not_a_variable(&name)));
        }
        if !seen.insert(name.clone()) {
            return Err(invalid(format!("{name} is given twice")));
        }
        let sealed = match v.value.as_deref() {
            None => stored.get(&name).cloned().flatten(),
            Some(s) if s == HIDDEN => stored.get(&name).cloned().flatten(),
            Some("") => None,
            Some(s) if s.contains(HIDDEN) => {
                return Err(invalid(format!(
                    "{name}: type the whole value (it still holds the hidden marker)"
                )))
            }
            Some(s) if s.chars().count() > crate::custom_agents::MAX_VALUE_CHARS => {
                return Err(invalid(format!(
                    "{name}: a value is at most {} characters",
                    crate::custom_agents::MAX_VALUE_CHARS
                )))
            }
            Some(s) => Some(seal(tenant, key, &name, s).map_err(internal)?),
        };
        new_rows.push((name, position as i32, v.secret, sealed));
    }
    let mut tx = pool.begin().await.map_err(internal)?;
    let keep: Vec<String> = new_rows.iter().map(|(n, ..)| n.clone()).collect();
    sqlx::query(
        "DELETE FROM project_variables WHERE tenant_id = $1 AND project_id = $2
            AND NOT (name = ANY ($3))",
    )
    .bind(tenant)
    .bind(key)
    .bind(&keep)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    for (name, position, secret, sealed) in new_rows {
        sqlx::query(
            "INSERT INTO project_variables (tenant_id, project_id, name, position, secret, sealed,
                                            updated_by, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, NOW())
             ON CONFLICT (tenant_id, project_id, name) DO UPDATE SET
               position = EXCLUDED.position, secret = EXCLUDED.secret, sealed = EXCLUDED.sealed,
               updated_by = EXCLUDED.updated_by, updated_at = NOW()",
        )
        .bind(tenant)
        .bind(key)
        .bind(&name)
        .bind(position)
        .bind(secret)
        .bind(sealed)
        .bind(by)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(())
}

/// The variables as the API shows them: names and whether set to anyone who
/// may see the project; a plain value to who may change them; a secret's
/// never.
async fn shown(pool: &PgPool, tenant: Uuid, key: Uuid, manage: bool) -> Result<Value, ApiError> {
    let mut out = Vec::new();
    for (name, secret, sealed) in rows(pool, tenant, key).await.map_err(internal)? {
        let opened = sealed.as_deref().and_then(|s| open(tenant, key, &name, s));
        let mut v = json!({"name": name, "secret": secret, "set": opened.is_some()});
        if manage {
            v["value"] = json!(match (&opened, secret) {
                (None, _) => String::new(),
                (Some(_), true) => HIDDEN.to_string(),
                (Some(value), false) => value.clone(),
            });
        }
        out.push(v);
    }
    Ok(json!({"variables": out, "can_manage": manage, "hidden": HIDDEN}))
}

/// `GET /api/v1/variables` (`?project=` in shared mode)
pub async fn get_variables(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Value>, ApiError> {
    let tenant = crate::mcp_servers::require_project_tools(&state, &caller).await?;
    let pool = crate::connections::pool(&state)?;
    Ok(Json(
        shown(pool, tenant, crate::settings::scope_project(), true).await?,
    ))
}

/// `PUT /api/v1/variables` (`?project=` in shared mode) —
/// `{"variables": [{name, secret, value}]}`: the whole set.
pub async fn put_variables(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<VariablesBody>,
) -> Result<Json<Value>, ApiError> {
    let tenant = crate::mcp_servers::require_project_tools(&state, &caller).await?;
    let pool = crate::connections::pool(&state)?;
    let key = crate::settings::scope_project();
    save(
        pool,
        tenant,
        key,
        *caller.context.principal_id.as_uuid(),
        &body.variables,
    )
    .await?;
    Ok(Json(shown(pool, tenant, key, true).await?))
}
