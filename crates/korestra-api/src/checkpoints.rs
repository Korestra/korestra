// SPDX-License-Identifier: Apache-2.0
//! When each agent last started.
//! A run reads what is newer than the START of the last
//! successful run — the start, not the end, so an item created while that run
//! was working is read by the next one.

use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

pub type Time = chrono::DateTime<chrono::Utc>;

/// Record that an agent starts now. Returns the start of its last
/// SUCCESSFUL run — what this run should read after — or `None` on a first
/// run (or after only failures).
pub async fn started(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    agent: &str,
    scope: &str,
) -> Result<Option<Time>, sqlx::Error> {
    let row = sqlx::query(
        "INSERT INTO agent_checkpoints (tenant_id, project_id, agent, scope, last_started_at,
                                        last_status)
         VALUES ($1, $2, $3, $4, NOW(), 'running')
         ON CONFLICT (tenant_id, project_id, agent, scope) DO UPDATE
            SET last_started_at = NOW(), last_status = 'running'
      RETURNING last_success_started_at",
    )
    .bind(tenant)
    .bind(project)
    .bind(agent)
    .bind(scope)
    .fetch_one(pool)
    .await?;
    Ok(row.get("last_success_started_at"))
}

/// Record how the run that `started` began has ended. `"succeeded"` moves
/// the checkpoint to that run's start; anything else leaves it where it was,
/// so the next run reads the same period again.
pub async fn finished(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    agent: &str,
    scope: &str,
    status: &str,
    detail: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE agent_checkpoints
            SET last_finished_at = NOW(),
                last_status = $5,
                detail = $6,
                last_success_started_at = CASE WHEN $5 = 'succeeded' THEN last_started_at
                                               ELSE last_success_started_at END
          WHERE tenant_id = $1 AND project_id = $2 AND agent = $3 AND scope = $4",
    )
    .bind(tenant)
    .bind(project)
    .bind(agent)
    .bind(scope)
    .bind(status)
    .bind(detail)
    .execute(pool)
    .await?;
    Ok(())
}

/// Every checkpoint of a project, for status output.
pub async fn list(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT agent, scope, last_started_at, last_success_started_at, last_finished_at,
                last_status, detail
           FROM agent_checkpoints WHERE tenant_id = $1 AND project_id = $2
          ORDER BY agent, scope",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "agent": r.get::<String, _>("agent"),
                "scope": r.get::<String, _>("scope"),
                "last_started_at": r.get::<Time, _>("last_started_at"),
                "reads_after": r.get::<Option<Time>, _>("last_success_started_at"),
                "last_finished_at": r.get::<Option<Time>, _>("last_finished_at"),
                "last_status": r.get::<String, _>("last_status"),
                "detail": r.get::<Value, _>("detail"),
            })
        })
        .collect())
}
