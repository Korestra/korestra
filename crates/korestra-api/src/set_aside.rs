// SPDX-License-Identifier: Apache-2.0
//! Items set aside by the project agent, reviewed by the owner.
//!
//! Only a project item that can be ignored — archived, superseded, a
//! duplicate — is set aside: what is not about the
//! project, and personal talk, is ignored and leaves no record. The agent's
//! verdict (`item_relevance`, `decided_by = 'model'`, `basis_hash = 'agent'`)
//! hides an item from memory and from chat's source search. The owner can
//! list those items, put one back or keep it set aside; their verdict
//! (`decided_by = 'owner'`) is never judged again — not by a changed
//! description, not by a later run. An extraction pass's "not about this
//! project" verdict only hides the revision it collected and is not listed.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

/// The prefix of the reason the agent gives an item it sets aside.
pub const PREFIX: &str = "set aside";

fn failed(e: sqlx::Error) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "set_aside_failed", "detail": e.to_string()})),
    )
}

fn ledger(state: &AppState) -> Result<PgPool, ApiError> {
    state.pg.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "ledger_unavailable"})),
        )
    })
}

/// Every item set aside in a project (by the agent or kept by the owner),
/// newest first; `readable` limits it to those sources (shared mode).
pub async fn list(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    readable: Option<&[Uuid]>,
) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query(
        r#"
        SELECT v.source_id, v.item_ref, v.container, v.reason, v.decided_by, v.decided_at,
               s.provider, s.name,
               (SELECT COALESCE(r.metadata->>'title', r.metadata->>'url')
                  FROM source_revisions r
                 WHERE r.tenant_id = v.tenant_id AND r.project_id = v.project_id
                   AND r.source_id = v.source_id AND r.item_ref = v.item_ref
                 ORDER BY r.observed_timestamp DESC LIMIT 1) AS title,
               (SELECT r.metadata->>'url'
                  FROM source_revisions r
                 WHERE r.tenant_id = v.tenant_id AND r.project_id = v.project_id
                   AND r.source_id = v.source_id AND r.item_ref = v.item_ref
                 ORDER BY r.observed_timestamp DESC LIMIT 1) AS url
          FROM item_relevance v
          JOIN sources s ON s.tenant_id = v.tenant_id AND s.project_id = v.project_id
                        AND s.id = v.source_id
         WHERE v.tenant_id = $1 AND v.project_id = $2 AND v.verdict = 'not_relevant'
           AND (v.decided_by = 'owner' OR v.basis_hash = 'agent')
           AND ($3::uuid[] IS NULL OR v.source_id = ANY($3))
         ORDER BY v.decided_at DESC
         LIMIT 500
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(readable.map(|r| r.to_vec()))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let item_ref: String = r.get("item_ref");
            json!({
                "source_id": r.get::<Uuid, _>("source_id"),
                "item_ref": item_ref,
                "title": r.get::<Option<String>, _>("title").unwrap_or_else(|| item_ref.clone()),
                "url": r.get::<Option<String>, _>("url"),
                "container": r.get::<String, _>("container"),
                "provider": r.get::<String, _>("provider"),
                "source": r.get::<String, _>("name"),
                "reason": r.get::<String, _>("reason"),
                "decided_by": r.get::<String, _>("decided_by"),
                "decided_at": r.get::<chrono::DateTime<chrono::Utc>, _>("decided_at"),
            })
        })
        .collect())
}

/// The owner's verdict on one item: `put_back` (about the project) or
/// `keep_excluded`. `false` when the item was never judged.
pub async fn decide(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    source: Uuid,
    item_ref: &str,
    put_back: bool,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let done = sqlx::query(
        "UPDATE item_relevance
            SET verdict = $5, decided_by = 'owner', basis_hash = 'owner', decided_at = NOW(),
                reason = $6
          WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3 AND item_ref = $4",
    )
    .bind(tenant)
    .bind(project)
    .bind(source)
    .bind(item_ref)
    .bind(if put_back { "relevant" } else { "not_relevant" })
    .bind(if put_back {
        "put back by the owner: about this project".to_string()
    } else {
        format!("{PREFIX}: kept set aside by the owner")
    })
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if done == 0 {
        return Ok(false);
    }
    if put_back {
        // Read again: what an extraction pass skipped as off-topic is due.
        sqlx::query(
            "DELETE FROM revision_distillations d
              USING source_revisions r
              WHERE d.tenant_id = $1 AND d.project_id = $2
                AND r.tenant_id = $1 AND r.project_id = $2 AND d.revision_id = r.id
                AND r.source_id = $3 AND r.item_ref = $4
                AND d.status = 'skipped' AND d.reason LIKE $5",
        )
        .bind(tenant)
        .bind(project)
        .bind(source)
        .bind(item_ref)
        .bind(format!("{}%", crate::relevance::SET_ASIDE))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// `GET /api/v1/projects/{id}/set-aside`
pub async fn get_set_aside(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let project = korestra_domain::ProjectId::from_uuid(project_id);
    state
        .authorize(
            &caller,
            Some(project),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let pool = ledger(&state)?;
    let scope = state.source_scope(&caller, project).await?;
    let items = list(
        &pool,
        *caller.context.tenant_id.as_uuid(),
        project_id,
        scope.as_ref().map(|s| s.sources.as_slice()),
    )
    .await
    .map_err(failed)?;
    // Places are not one source's items: listed to whoever reads the
    // project's content, as the places the agent watches are.
    let places = list_places(&pool, *caller.context.tenant_id.as_uuid(), project_id)
        .await
        .map_err(failed)?;
    Ok(Json(json!({ "items": items, "places": places })))
}

/// An item (`source_id` + `item_ref`) or a place (`place_id`).
#[derive(Debug, Deserialize)]
pub struct Decision {
    #[serde(default)]
    pub source_id: Option<Uuid>,
    #[serde(default)]
    pub item_ref: Option<String>,
    #[serde(default)]
    pub place_id: Option<Uuid>,
    /// `put_back` | `keep_excluded`
    pub action: String,
}

/// `POST /api/v1/projects/{id}/set-aside/decide`
pub async fn post_decide(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
    Json(body): Json<Decision>,
) -> Result<Json<Value>, ApiError> {
    let project = korestra_domain::ProjectId::from_uuid(project_id);
    state
        .authorize(
            &caller,
            Some(project),
            korestra_domain::authz::Action::ReviewDecide,
        )
        .await?;
    let put_back = match body.action.as_str() {
        "put_back" => true,
        "keep_excluded" => false,
        _ => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(
                    json!({"error": "action_not_allowed", "allowed": ["put_back", "keep_excluded"]}),
                ),
            ))
        }
    };
    let pool = ledger(&state)?;
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "item_not_found"})),
        )
    };
    if let Some(place) = body.place_id {
        if !decide_place(
            &pool,
            *caller.context.tenant_id.as_uuid(),
            project_id,
            place,
            put_back,
        )
        .await
        .map_err(failed)?
        {
            return Err(not_found());
        }
        return Ok(Json(json!({
            "place_id": place,
            "verdict": if put_back { "put_back" } else { "set_aside" },
            "decided_by": "owner",
        })));
    }
    let (Some(source_id), Some(item_ref)) = (body.source_id, body.item_ref.clone()) else {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "give source_id and item_ref, or place_id"})),
        ));
    };
    // Shared mode: only an item of a source the caller may read.
    if let Some(scope) = state.source_scope(&caller, project).await? {
        if !scope.sources.contains(&source_id) {
            return Err(not_found());
        }
    }
    let found = decide(
        &pool,
        *caller.context.tenant_id.as_uuid(),
        project_id,
        source_id,
        &item_ref,
        put_back,
    )
    .await
    .map_err(failed)?;
    if !found {
        return Err(not_found());
    }
    Ok(Json(json!({
        "item_ref": item_ref,
        "verdict": if put_back { "relevant" } else { "not_relevant" },
        "decided_by": "owner",
    })))
}

/// Places one run may set aside; places listed in a run's prompt.
pub const MAX_PLACES_PER_RUN: usize = 10;
/// Places set aside per project, at most.
pub const MAX_PLACES: i64 = 200;
pub const PLACES_LISTED: usize = 60;

/// Set aside a whole place for the project agent (a channel, a repository, a
/// Jira project, a space): only listed, later runs are told to skip it. The
/// owner's verdict stands: a place they put back is refused, one they kept
/// set aside keeps their words.
pub async fn set_aside_place(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    run: Uuid,
    place: &crate::agent_sources::Place,
    reason: &str,
) -> Result<(), String> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT verdict FROM set_aside_places
          WHERE tenant_id = $1 AND project_id = $2 AND provider = $3
            AND lower(container) = lower($4) AND item = $5 AND decided_by = 'owner'",
    )
    .bind(tenant)
    .bind(project)
    .bind(&place.provider)
    .bind(&place.container)
    .bind(&place.item)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    match owner.as_deref() {
        Some("put_back") => {
            return Err(format!(
                "{} was put back by the owner: it is about this project; do not set it aside",
                place.label
            ))
        }
        Some(_) => return Ok(()),
        None => {}
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM set_aside_places WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if count >= MAX_PLACES {
        return Err(format!(
            "this project already has {MAX_PLACES} places set aside"
        ));
    }
    sqlx::query(
        "INSERT INTO set_aside_places (tenant_id, project_id, id, provider, kind, container, item,
                                       url, label, reason, run_id, decided_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NOW())
         ON CONFLICT (tenant_id, project_id, provider, lower(container), item) DO UPDATE
            SET reason = EXCLUDED.reason, kind = EXCLUDED.kind, url = EXCLUDED.url,
                label = EXCLUDED.label, run_id = EXCLUDED.run_id, decided_at = NOW()
          WHERE set_aside_places.decided_by = 'model'",
    )
    .bind(tenant)
    .bind(project)
    .bind(Uuid::new_v4())
    .bind(&place.provider)
    .bind(&place.kind)
    .bind(&place.container)
    .bind(&place.item)
    .bind(&place.url)
    .bind(&place.label)
    .bind(reason)
    .bind(run)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// The places set aside, newest first.
pub async fn list_places(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, provider, kind, container, item, url, label, reason, decided_by, decided_at
           FROM set_aside_places
          WHERE tenant_id = $1 AND project_id = $2 AND verdict = 'set_aside'
          ORDER BY decided_at DESC
          LIMIT 500",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id"),
                "provider": r.get::<String, _>("provider"),
                "kind": r.get::<String, _>("kind"),
                "container": r.get::<String, _>("container"),
                "item": r.get::<String, _>("item"),
                "url": r.get::<String, _>("url"),
                "label": r.get::<String, _>("label"),
                "reason": r.get::<String, _>("reason"),
                "decided_by": r.get::<String, _>("decided_by"),
                "decided_at": r.get::<chrono::DateTime<chrono::Utc>, _>("decided_at"),
            })
        })
        .collect())
}

/// The lines a run's prompt lists: the places to skip.
pub async fn place_lines(pool: &PgPool, tenant: Uuid, project: Uuid) -> Vec<String> {
    list_places(pool, tenant, project)
        .await
        .unwrap_or_default()
        .iter()
        .take(PLACES_LISTED)
        .map(|p| {
            format!(
                "- {} ({}): {}",
                p["label"].as_str().unwrap_or_default(),
                p["url"].as_str().unwrap_or_default(),
                p["reason"].as_str().unwrap_or_default()
            )
        })
        .collect()
}

/// The owner's verdict on a place: `put_back` (about the project; the agent
/// never sets it aside again) or keep it set aside. `false` when unknown.
pub async fn decide_place(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    place: Uuid,
    put_back: bool,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE set_aside_places
            SET verdict = $4, decided_by = 'owner', decided_at = NOW(),
                reason = CASE WHEN $4 = 'put_back' THEN 'put back by the owner: about this project'
                              ELSE reason END
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(place)
    .bind(if put_back { "put_back" } else { "set_aside" })
    .execute(pool)
    .await?
    .rows_affected();
    Ok(done > 0)
}
