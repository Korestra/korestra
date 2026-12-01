// SPDX-License-Identifier: Apache-2.0
//! Open loops: promises
//! and unanswered questions beside project memory, not inside it.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

const MAX_TEXT: usize = 2_000;

#[derive(Debug, Deserialize)]
pub struct NewLoop {
    pub text: String,
    #[serde(default)]
    pub citations: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct CloseLoop {
    pub citation: String,
}

fn tidy(s: &str) -> String {
    let t = s.split_whitespace().collect::<Vec<_>>().join(" ");
    t.chars().take(MAX_TEXT).collect()
}

fn citations(list: &[String]) -> Result<Vec<String>, String> {
    let out: Vec<String> = list
        .iter()
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .take(12)
        .collect();
    if out.is_empty() {
        return Err("a loop needs a citation: the item the promise or question comes from".into());
    }
    Ok(out)
}

/// Record a loop. Does not publish a claim.
pub async fn record(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    text: &str,
    cites: &[String],
    by: &str,
) -> Result<Uuid, String> {
    let text = tidy(text);
    if text.is_empty() {
        return Err("say the promise or the question".into());
    }
    if by != "agent" && by != "owner" {
        return Err("proposed_by must be agent or owner".into());
    }
    let cites = citations(cites)?;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO open_loops (tenant_id, project_id, id, text, citations, proposed_by)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(&text)
    .bind(Value::Array(cites.into_iter().map(Value::String).collect()))
    .bind(by)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(id)
}

/// Close a loop from an item that was kept. The citation must be that
/// item's ref, its revision id or the revision id's first 8 or more hex
/// digits (`store_reference`'s "reference"), and the item must be in
/// `agent_kept`.
pub async fn close_from_kept(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    id: Uuid,
    citation: &str,
) -> Result<(), String> {
    let citation = citation.trim();
    if citation.is_empty() {
        return Err("name the kept item that closes it".into());
    }
    let prefix = (citation.len() >= 8 && citation.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| citation.to_ascii_lowercase());
    let kept: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM agent_kept k
            JOIN source_revisions r
              ON r.tenant_id = k.tenant_id AND r.project_id = k.project_id
             AND r.source_id = k.source_id AND r.id = k.revision_id
            WHERE k.tenant_id = $1 AND k.project_id = $2
              AND (r.item_ref = $3 OR r.id::text = $3
                   OR ($4::text IS NOT NULL AND starts_with(r.id::text, $4)))
         )",
    )
    .bind(tenant)
    .bind(project)
    .bind(citation)
    .bind(prefix)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if !kept {
        return Err(
            "a loop is closed only from an item that was kept as a reference: cite \
                    the L id of an item you kept with store_reference or store_items in this \
                    run, or the \"reference\" store_reference gave"
                .into(),
        );
    }
    let n = sqlx::query(
        "UPDATE open_loops SET status = 'closed', closed_by = $4, closed_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND status = 'open'",
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(citation)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    if n.rows_affected() == 0 {
        return Err("that loop is not open".into());
    }
    Ok(())
}

pub async fn list_open(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Vec<Value>, String> {
    let rows = sqlx::query(
        "SELECT id, text, citations, proposed_by, created_at FROM open_loops
          WHERE tenant_id = $1 AND project_id = $2 AND status = 'open'
          ORDER BY created_at",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let at: DateTime<Utc> = r.get("created_at");
            json!({
                "id": r.get::<Uuid, _>("id"),
                "text": r.get::<String, _>("text"),
                "citations": r.get::<Value, _>("citations"),
                "proposed_by": r.get::<String, _>("proposed_by"),
                "created_at": at.to_rfc3339(),
            })
        })
        .collect())
}

/// Lines for the project agent's prompt.
pub async fn prompt_lines(pool: &PgPool, tenant: Uuid, project: Uuid) -> Vec<String> {
    let Ok(rows) = list_open(pool, tenant, project).await else {
        return Vec::new();
    };
    rows.into_iter()
        .map(|v| {
            format!(
                "- {} {} (cites {})",
                v["id"].as_str().unwrap_or(""),
                v["text"].as_str().unwrap_or(""),
                v["citations"]
            )
        })
        .collect()
}

async fn guard(
    state: &AppState,
    caller: &Caller,
    id: Uuid,
    write: bool,
) -> Result<PgPool, ApiError> {
    state
        .authorize(
            caller,
            Some(korestra_domain::ProjectId::from_uuid(id)),
            if write {
                korestra_domain::authz::Action::ReviewDecide
            } else {
                korestra_domain::authz::Action::ReadContent
            },
        )
        .await?;
    state.pg.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "ledger_unavailable"})),
        )
    })
}

/// `GET /api/v1/projects/{id}/loops`
pub async fn get_loops(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let pool = guard(&state, &caller, id, false).await?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let loops = list_open(&pool, tenant, id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "loops_failed", "detail": e})),
        )
    })?;
    Ok(Json(json!({"loops": loops})))
}

/// `POST /api/v1/projects/{id}/loops`
pub async fn post_loop(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(body): Json<NewLoop>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let pool = guard(&state, &caller, id, true).await?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let loop_id = record(&pool, tenant, id, &body.text, &body.citations, "owner")
        .await
        .map_err(|e| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": "not_recorded", "detail": e})),
            )
        })?;
    Ok((StatusCode::CREATED, Json(json!({"id": loop_id}))))
}

/// `POST /api/v1/projects/{id}/loops/{loop_id}/dismiss`
pub async fn dismiss_loop(
    State(state): State<AppState>,
    caller: Caller,
    Path((id, loop_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, ApiError> {
    let pool = guard(&state, &caller, id, true).await?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let n = sqlx::query(
        "UPDATE open_loops SET status = 'dismissed', closed_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3 AND status = 'open'",
    )
    .bind(tenant)
    .bind(id)
    .bind(loop_id)
    .execute(&pool)
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "loops_failed", "detail": e.to_string()})),
        )
    })?;
    if n.rows_affected() == 0 {
        return Err((StatusCode::NOT_FOUND, Json(json!({"error": "not_open"}))));
    }
    Ok(Json(json!({"id": loop_id, "status": "dismissed"})))
}
