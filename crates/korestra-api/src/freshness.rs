// SPDX-License-Identifier: Apache-2.0
//! Policy freshness.
//! An optional review-by date on a source or a memory heading. Ask shows it
//! when the date is before today.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

#[derive(Debug, Deserialize)]
pub struct FreshnessBody {
    #[serde(default)]
    pub source_id: Option<Uuid>,
    #[serde(default)]
    pub heading: Option<String>,
    /// `YYYY-MM-DD`, or empty to clear it.
    #[serde(default)]
    pub review_by: Option<String>,
}

fn parse_date(raw: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
        .map_err(|_| "review_by is a date, YYYY-MM-DD".into())
}

pub async fn due_lines(pool: &PgPool, tenant: Uuid, project: Uuid) -> Vec<String> {
    let today = chrono::Utc::now().date_naive();
    let mut lines = Vec::new();
    let sources = sqlx::query(
        "SELECT name, review_by FROM sources
          WHERE tenant_id = $1 AND project_id = $2 AND review_by IS NOT NULL AND review_by < $3
          ORDER BY name",
    )
    .bind(tenant)
    .bind(project)
    .bind(today)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for row in sources {
        let name: String = row.get("name");
        let date: NaiveDate = row.get("review_by");
        lines.push(format!("{name} was due for review on {date}"));
    }
    let sections = sqlx::query(
        "SELECT heading, review_by FROM memory_section_reviews
          WHERE tenant_id = $1 AND project_id = $2 AND review_by < $3
          ORDER BY heading",
    )
    .bind(tenant)
    .bind(project)
    .bind(today)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for row in sections {
        let heading: String = row.get("heading");
        let date: NaiveDate = row.get("review_by");
        lines.push(format!(
            "the memory section {heading} was due for review on {date}"
        ));
    }
    lines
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

/// `GET /api/v1/projects/{id}/freshness`
pub async fn get_freshness(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let pool = guard(&state, &caller, id, false).await?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let sources = sqlx::query(
        "SELECT id, name, provider, review_by FROM sources
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY name",
    )
    .bind(tenant)
    .bind(id)
    .fetch_all(&pool)
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "freshness_failed", "detail": e.to_string()})),
        )
    })?;
    let sections = sqlx::query(
        "SELECT heading, review_by FROM memory_section_reviews
          WHERE tenant_id = $1 AND project_id = $2 ORDER BY heading",
    )
    .bind(tenant)
    .bind(id)
    .fetch_all(&pool)
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "freshness_failed", "detail": e.to_string()})),
        )
    })?;
    let due = due_lines(&pool, tenant, id).await;
    Ok(Json(json!({
        "sources": sources.into_iter().map(|r| {
            let date: Option<NaiveDate> = r.get("review_by");
            json!({
                "id": r.get::<Uuid, _>("id"),
                "name": r.get::<String, _>("name"),
                "provider": r.get::<String, _>("provider"),
                "review_by": date.map(|d| d.to_string()),
            })
        }).collect::<Vec<_>>(),
        "sections": sections.into_iter().map(|r| {
            let date: NaiveDate = r.get("review_by");
            json!({"heading": r.get::<String, _>("heading"), "review_by": date.to_string()})
        }).collect::<Vec<_>>(),
        "due": due,
    })))
}

/// `PUT /api/v1/projects/{id}/freshness`
pub async fn put_freshness(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(body): Json<FreshnessBody>,
) -> Result<Json<Value>, ApiError> {
    let pool = guard(&state, &caller, id, true).await?;
    let tenant = *caller.context.tenant_id.as_uuid();
    let date = match body
        .review_by
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(parse_date(raw).map_err(|e| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": "invalid_date", "detail": e})),
            )
        })?),
        None => None,
    };
    if let Some(source) = body.source_id {
        let n = sqlx::query(
            "UPDATE sources SET review_by = $4, updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(tenant)
        .bind(id)
        .bind(source)
        .bind(date)
        .execute(&pool)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "freshness_failed", "detail": e.to_string()})),
            )
        })?;
        if n.rows_affected() == 0 {
            return Err((
                StatusCode::NOT_FOUND,
                Json(json!({"error": "source_not_found"})),
            ));
        }
    } else if let Some(heading) = body
        .heading
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let heading: String = heading.chars().take(200).collect();
        match date {
            Some(date) => {
                sqlx::query(
                    "INSERT INTO memory_section_reviews (tenant_id, project_id, heading, review_by)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (tenant_id, project_id, heading)
                     DO UPDATE SET review_by = EXCLUDED.review_by",
                )
                .bind(tenant)
                .bind(id)
                .bind(&heading)
                .bind(date)
                .execute(&pool)
                .await
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": "freshness_failed", "detail": e.to_string()})),
                    )
                })?;
            }
            None => {
                sqlx::query(
                    "DELETE FROM memory_section_reviews
                      WHERE tenant_id = $1 AND project_id = $2 AND heading = $3",
                )
                .bind(tenant)
                .bind(id)
                .bind(&heading)
                .execute(&pool)
                .await
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": "freshness_failed", "detail": e.to_string()})),
                    )
                })?;
            }
        }
    } else {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(
                json!({"error": "source_or_heading", "detail": "name a source or a memory heading"}),
            ),
        ));
    }
    let due = due_lines(&pool, tenant, id).await;
    Ok(Json(json!({"due": due})))
}
