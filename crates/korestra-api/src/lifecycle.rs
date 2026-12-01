// SPDX-License-Identifier: Apache-2.0
//! Project lifecycle and export-preview routes.
//!
//! These are deliberately NOT part of the generic settings PATCH. Archiving
//! and deleting have operational consequences (collection stops; delivery is
//! suppressed), so they are explicit, server-confirmed operations that
//! report what they actually did.
//!
//! Authorization: same local session guard as every other route, plus the
//! project-belongs-to-this-tenant check before anything is exposed or
//! changed. An unknown project is 404 (never a leak that it exists).
//!
//! Storage note: the durable lifecycle table lives in the SQL ledger. With
//! no database configured (dev/offline) the registry flag is still updated so
//! the UI stays truthful, and the response says the operational guarantee is
//! unavailable rather than pretending collection was stopped.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use korestra_domain::ProjectId;
use korestra_storage::lifecycle::{LifecycleError, LifecycleState, ProjectLifecycleService};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::caller::Caller;
use crate::AppState;

/// Audiences an export may target. Local mode deliberately supports only
/// audiences that stay inside the local trust boundary: the owner, and a
/// redacted summary that carries no source excerpts. Anything that would
/// publish private source-derived content outward is refused here rather
/// than filtered in the client.
const SUPPORTED_AUDIENCES: &[&str] = &["owner", "redacted_summary"];

#[derive(Debug, Deserialize, Default)]
pub struct ArchiveRequest {
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Deserialize)]
pub struct DeleteRequest {
    /// The project slug, retyped by the operator. Deletion is irreversible,
    /// so it must be confirmed explicitly — never inferred from the request.
    pub confirm_slug: String,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Deserialize)]
pub struct ExportPreviewRequest {
    pub audience: String,
}

type ApiError = (StatusCode, Json<serde_json::Value>);

fn not_found() -> ApiError {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": "project_not_found"})),
    )
}

fn internal(detail: String) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "lifecycle_failed", "detail": detail})),
    )
}

/// Load the project, enforcing tenant ownership. Returns 404 for both
/// "absent" and "other tenant" so existence is not disclosed.
async fn authorized_project(
    state: &AppState,
    caller: &Caller,
    id: Uuid,
) -> Result<korestra_domain::Project, ApiError> {
    state
        .projects
        .get_project(caller.context.tenant_id, ProjectId::from_uuid(id))
        .await
        .map_err(|e| internal(e.to_string()))?
        .ok_or_else(not_found)
}

fn map_lifecycle_error(e: LifecycleError) -> ApiError {
    match e {
        LifecycleError::NotFound => not_found(),
        LifecycleError::Deleted => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "project_deleted",
                "detail": "deletion is terminal; an archived-state change cannot revive it"
            })),
        ),
        other => internal(other.to_string()),
    }
}

/// Mirror the lifecycle change onto the registry when no SQL ledger is
/// configured, so the UI does not show a stale flag. Returns the settings
/// version bump result; failures surface as 500 rather than a false success.
async fn set_registry_archived(
    state: &AppState,
    mut project: korestra_domain::Project,
    archived: bool,
) -> Result<(), ApiError> {
    let expected = project.settings_version;
    project
        .update_settings(
            expected,
            korestra_domain::ProjectSettingsUpdate {
                archived: Some(archived),
                ..Default::default()
            },
        )
        .map_err(|e| internal(e.to_string()))?;
    state
        .projects
        .update_project(&project, expected)
        .await
        .map_err(|e| internal(e.to_string()))
}

pub async fn archive_project(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    body: Option<Json<ArchiveRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(id)),
            korestra_domain::authz::Action::ManageSources,
        )
        .await?;
    let project = authorized_project(&state, &caller, id).await?;
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let actor = caller.context.principal_id.to_string();

    let (lifecycle, collection_stopped) = match state.pg.clone() {
        Some(pool) => {
            let svc = ProjectLifecycleService::new(pool);
            let st = svc
                .archive(
                    caller.context.tenant_id,
                    ProjectId::from_uuid(id),
                    &actor,
                    &req.reason,
                )
                .await
                .map_err(map_lifecycle_error)?;
            (st, true)
        }
        // No ledger: the registry flag is still updated, but we must not
        // claim the operational guarantee we cannot deliver here.
        None => {
            set_registry_archived(&state, project, true).await?;
            (LifecycleState::Archived, false)
        }
    };

    Ok((
        StatusCode::OK,
        Json(json!({
            "lifecycle": lifecycle.as_str(),
            "collection_stopped": collection_stopped,
            "note": if collection_stopped {
                "source schedules disabled and queued collection jobs will not run"
            } else {
                "no local ledger configured: archived in the registry only, no collection jobs exist to stop"
            },
        })),
    ))
}

pub async fn unarchive_project(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(id)),
            korestra_domain::authz::Action::ManageSources,
        )
        .await?;
    let project = authorized_project(&state, &caller, id).await?;
    let actor = caller.context.principal_id.to_string();

    let lifecycle = match state.pg.clone() {
        Some(pool) => ProjectLifecycleService::new(pool)
            .unarchive(caller.context.tenant_id, ProjectId::from_uuid(id), &actor)
            .await
            .map_err(map_lifecycle_error)?,
        None => {
            set_registry_archived(&state, project, false).await?;
            LifecycleState::Active
        }
    };

    Ok((
        StatusCode::OK,
        Json(json!({
            "lifecycle": lifecycle.as_str(),
            "collection_resumed": lifecycle == LifecycleState::Active,
        })),
    ))
}

pub async fn delete_project(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(req): Json<DeleteRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(id)),
            korestra_domain::authz::Action::ManageTenant,
        )
        .await?;
    let project = authorized_project(&state, &caller, id).await?;

    // Irreversible: require the operator to retype the slug. This is the
    // explicit confirmation, checked server-side.
    if req.confirm_slug.trim() != project.slug.as_str() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "confirmation_mismatch",
                "detail": "retype the project slug exactly to confirm deletion"
            })),
        ));
    }

    let actor = caller.context.principal_id.to_string();
    let invalidated = match state.pg.clone() {
        Some(pool) => {
            let report = ProjectLifecycleService::new(pool.clone())
                .delete(
                    caller.context.tenant_id,
                    ProjectId::from_uuid(id),
                    &actor,
                    &req.reason,
                )
                .await
                .map_err(map_lifecycle_error)?;
            // MEMORY.md is a projection too.
            let not_removed = crate::memory::remove_files(
                &pool,
                *caller.context.tenant_id.as_uuid(),
                id,
                crate::inbox::project_folder(&state, id).as_deref(),
            )
            .await;
            for e in &not_removed {
                tracing::warn!(error = %e, "MEMORY.md could not be removed with its project");
            }
            let mut out = json!({
                "schedules_disabled": report.schedules_disabled,
                "jobs_cancelled": report.jobs_cancelled,
                "projections_dropped": report.projections_dropped,
                "claims_suppressed": report.claims_tombstoned,
            });
            if !not_removed.is_empty() {
                out["memory_file_not_removed"] = json!(not_removed);
            }
            out
        }
        None => {
            // Registry-only mode: mark it archived so it stops appearing as
            // active, and report honestly that no derivatives existed.
            set_registry_archived(&state, project, true).await?;
            json!({
                "schedules_disabled": 0,
                "jobs_cancelled": 0,
                "projections_dropped": 0,
                "claims_suppressed": 0,
                "note": "no local ledger configured: no derived data existed to invalidate",
            })
        }
    };

    Ok((
        StatusCode::OK,
        Json(json!({
            "lifecycle": "deleted",
            "invalidated": invalidated,
            "evidence_retained": true,
            "note": "delivery is suppressed immediately; exact evidence is retained until an explicit purge",
        })),
    ))
}

/// Server-computed export audience preview. The policy decision and the
/// counting both happen here: the client never decides what is includable.
pub async fn export_preview(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(req): Json<ExportPreviewRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(id)),
            korestra_domain::authz::Action::Export,
        )
        .await?;
    let _project = authorized_project(&state, &caller, id).await?;
    let audience = req.audience.trim().to_ascii_lowercase();

    // Refuse unsupported/unsafe audiences BEFORE counting anything, so a
    // refusal never discloses how much content exists.
    if !SUPPORTED_AUDIENCES.contains(&audience.as_str()) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "refused": true,
                "audience": audience,
                "refusal_reason": format!(
                    "audience '{audience}' is not supported in local mode; \
                     exporting outside the local trust boundary needs an \
                     explicitly authorized policy. Supported: {}",
                    SUPPORTED_AUDIENCES.join(", ")
                ),
                "download_url": serde_json::Value::Null,
                "content": serde_json::Value::Null,
            })),
        ));
    }

    // Count what WOULD be exported under this audience, applying the same
    // lifecycle/tombstone suppression the delivery path uses.
    let (included, excluded, lifecycle) = match state.pg.clone() {
        Some(pool) => {
            let svc = ProjectLifecycleService::new(pool.clone());
            let state_now = svc
                .state(caller.context.tenant_id, ProjectId::from_uuid(id))
                .await
                .map_err(map_lifecycle_error)?;
            if !state_now.allows_delivery() {
                // A deleted project exports nothing, regardless of audience.
                (0i64, 0i64, state_now)
            } else {
                let included: i64 = sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*) FROM claim_history h
                     WHERE h.tenant_id = $1 AND h.project_id = $2
                       AND h.lifecycle = 'current' AND h.review_status = 'approved'
                       AND NOT EXISTS (
                           SELECT 1 FROM claim_tombstones t
                            WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                              AND t.claim_id = h.claim_id
                       )
                    "#,
                )
                .bind(*caller.context.tenant_id.as_uuid())
                .bind(id)
                .fetch_one(&pool)
                .await
                .map_err(|e| internal(e.to_string()))?;
                // Everything current that is NOT includable: pending review,
                // or suppressed by a tombstone.
                let excluded: i64 = sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*) FROM claim_history h
                     WHERE h.tenant_id = $1 AND h.project_id = $2
                       AND h.lifecycle = 'current'
                       AND (h.review_status <> 'approved'
                            OR EXISTS (
                                SELECT 1 FROM claim_tombstones t
                                 WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                                   AND t.claim_id = h.claim_id
                            ))
                    "#,
                )
                .bind(*caller.context.tenant_id.as_uuid())
                .bind(id)
                .fetch_one(&pool)
                .await
                .map_err(|e| internal(e.to_string()))?;
                (included, excluded, state_now)
            }
        }
        None => (0, 0, LifecycleState::Active),
    };

    // A redacted summary carries counts and structure only: no statements,
    // no quotes. Say so in the preview so the operator knows what they are
    // about to hand over.
    let contents_note = if audience == "redacted_summary" {
        "counts and claim structure only; no claim statements or evidence quotes"
    } else {
        "approved current claims with their citations"
    };

    Ok((
        StatusCode::OK,
        Json(json!({
            "refused": false,
            "audience": audience,
            "lifecycle": lifecycle.as_str(),
            "included_count": included,
            "excluded_count": excluded,
            "contents": contents_note,
            "note": "preview only — nothing has been exported or sent anywhere",
            "download_url": serde_json::Value::Null,
            "content": serde_json::Value::Null,
        })),
    ))
}
