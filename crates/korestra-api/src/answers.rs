// SPDX-License-Identifier: Apache-2.0
//! Q&A answer routes. Authorization: session-guarded like every
//! other route; project ownership is validated against the request
//! context tenant before any content is exposed. Delivery-time recheck:
//! answers are computed per request from the scoped ledger (no stale
//! cache); tombstones suppress revoked claims on every call.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use korestra_domain::{ClaimId, ProjectId};
use korestra_storage::answer::{AnswerQuery, AnswerService};
use serde::Deserialize;
use uuid::Uuid;

use crate::caller::Caller;
use crate::AppState;

#[derive(Deserialize)]
pub struct AskRequest {
    pub question: String,
    #[serde(default)]
    pub include_pending: bool,
    #[serde(default = "default_limit")]
    pub limit: u32,
}

fn default_limit() -> u32 {
    20
}

fn no_database() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "error": "ledger_unavailable",
            "detail": "answers require the SQL ledger (configure the local database)"
        })),
    )
}

pub async fn ask(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path(project_id): axum::extract::Path<Uuid>,
    Json(req): Json<AskRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::Ask,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err(no_database());
    };
    // Authorization: project must exist AND belong to the context tenant.
    let project_ok = state
        .projects
        .get_project(caller.context.tenant_id, ProjectId::from_uuid(project_id))
        .await
        .ok()
        .flatten()
        .is_some();
    if !project_ok {
        // Privacy-preserving: unknown project == not-found.
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "project_not_found"})),
        ));
    }
    if req.question.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "empty_question"})),
        ));
    }
    if req.limit == 0 || req.limit > 100 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "limit_out_of_range"})),
        ));
    }
    // Source-aware scope: a project role does not grant sight of evidence
    // from a source this person may not read. Computed before retrieval and
    // applied inside the query.
    let service = match state
        .source_scope(&caller, ProjectId::from_uuid(project_id))
        .await?
    {
        Some(scope) => AnswerService::new(pool).with_scope(scope),
        None => AnswerService::new(pool),
    };
    let mut q = AnswerQuery::new(
        caller.context,
        ProjectId::from_uuid(project_id),
        &req.question,
    );
    q.include_pending = req.include_pending;
    q.limit = req.limit;
    let answer = service.answer(&q).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "answer_failed", "detail": e.to_string()})),
        )
    })?;
    Ok((
        StatusCode::OK,
        Json(serde_json::to_value(answer).unwrap_or_default()),
    ))
}

#[derive(Deserialize)]
pub struct RevokeRequest {
    pub claim_id: Uuid,
}

pub async fn revoke_claim(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path(project_id): axum::extract::Path<Uuid>,
    Json(req): Json<RevokeRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::Revoke,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err(no_database());
    };
    let project_ok = state
        .projects
        .get_project(caller.context.tenant_id, ProjectId::from_uuid(project_id))
        .await
        .ok()
        .flatten()
        .is_some();
    if !project_ok {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "project_not_found"})),
        ));
    }
    let service = AnswerService::new(pool.clone());
    service
        .revoke_claim(
            caller.context.tenant_id,
            ProjectId::from_uuid(project_id),
            ClaimId::from_uuid(req.claim_id),
        )
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "revoke_failed", "detail": e.to_string()})),
            )
        })?;
    // The memory file on disk drops the line at once;
    // the ledger already suppresses it everywhere.
    let not_written = crate::memory::refresh_files(
        &pool,
        *caller.context.tenant_id.as_uuid(),
        project_id,
        crate::inbox::project_folder(&state, project_id).as_deref(),
    )
    .await;
    for e in &not_written {
        tracing::warn!(error = %e, "MEMORY.md could not be rewritten after a revocation");
    }
    let mut body = serde_json::json!({"revoked": req.claim_id});
    if !not_written.is_empty() {
        body["memory_file_not_written"] = serde_json::json!(not_written);
    }
    Ok((StatusCode::OK, Json(body)))
}

pub async fn claim_history(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path((project_id, claim_id)): axum::extract::Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err(no_database());
    };
    let project_ok = state
        .projects
        .get_project(caller.context.tenant_id, ProjectId::from_uuid(project_id))
        .await
        .ok()
        .flatten()
        .is_some();
    if !project_ok {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "project_not_found"})),
        ));
    }
    let service = AnswerService::new(pool);
    let timeline = service
        .why_timeline(
            &caller.context,
            ProjectId::from_uuid(project_id),
            ClaimId::from_uuid(claim_id),
        )
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "history_failed", "detail": e.to_string()})),
            )
        })?;
    Ok((
        StatusCode::OK,
        Json(serde_json::to_value(timeline).unwrap_or_default()),
    ))
}

#[derive(Deserialize)]
pub struct SearchRequest {
    pub query: String,
    /// Pending claims are a separate universe. They surface only when the
    /// caller asks for them and stay labeled `pending` in the response; the
    /// API never upgrades a label.
    #[serde(default)]
    pub include_pending: bool,
    #[serde(default = "default_limit")]
    pub limit: u32,
}

/// Lexical search over the authorized claim projection.
///
/// This is the route the read-only MCP tool `korestra_search` and any REST client
/// call; it runs the SAME `RetrievalService` the CLI uses, so there is one
/// authorization path and not a parallel one. Delivery rules are the
/// service's: a deleted project's rows stay in `claim_history` but are never
/// delivered, and the rebuild of the projection is lifecycle-gated so it
/// cannot resurrect them.
pub async fn search(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path(project_id): axum::extract::Path<Uuid>,
    Json(req): Json<SearchRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::Search,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err(no_database());
    };
    // Authorization precedes retrieval: unknown project and other-tenant
    // project are indistinguishable from here (no existence leak).
    let project_ok = state
        .projects
        .get_project(caller.context.tenant_id, ProjectId::from_uuid(project_id))
        .await
        .ok()
        .flatten()
        .is_some();
    if !project_ok {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "project_not_found"})),
        ));
    }
    if req.query.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "empty_query"})),
        ));
    }
    // Refused, not silently clamped: a caller that asked for 5000 rows
    // should learn its request was out of bounds.
    if req.limit == 0 || req.limit > korestra_domain::MAX_LIMIT {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "limit_out_of_range"})),
        ));
    }

    let project = ProjectId::from_uuid(project_id);
    let source_scope = state.source_scope(&caller, project).await?;
    let retrieval = match source_scope.clone() {
        Some(scope) => {
            korestra_storage::retrieval::RetrievalService::new(pool.clone()).with_scope(scope)
        }
        None => korestra_storage::retrieval::RetrievalService::new(pool.clone()),
    };
    // `claim_fts` is maintained incrementally by DB triggers; only backfill
    // lazily if the projection is empty while active claims exist.
    retrieval
        .ensure_fts(caller.context.tenant_id, project)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "search_failed", "detail": e.to_string()})),
            )
        })?;

    let review_mode = if req.include_pending {
        korestra_domain::ReviewMode::PendingExplicit
    } else {
        korestra_domain::ReviewMode::AcceptedCurrent
    };
    let mut result = crate::rag::search_claims_hybrid(
        &pool,
        source_scope.as_ref(),
        &retrieval,
        &caller.context,
        project,
        &req.query,
        review_mode,
        req.limit,
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "search_failed", "detail": e.to_string()})),
        )
    })?;
    if result.items.len() > req.limit as usize {
        result.items.truncate(req.limit as usize);
        result.partial = true;
    }

    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "items": result.items,
            "total_in_scope": result.total_in_scope,
            "partial": result.partial,
            "review_mode": if req.include_pending { "pending-explicit" } else { "accepted-current" },
        })),
    ))
}

#[derive(Deserialize)]
pub struct ReferenceSearchRequest {
    pub query: String,
    #[serde(default = "default_reference_limit")]
    pub limit: u32,
    /// Optional provider filter (e.g. "github", "jira", "confluence", "slack",
    /// "google_drive", "google_chat", "upload", "web").
    #[serde(default)]
    pub provider: Option<String>,
    /// Optional entry kind filter: "content" or "history".
    #[serde(default)]
    pub entry_kind: Option<String>,
}

fn default_reference_limit() -> u32 {
    15
}

/// Hybrid search over the project's reference archive ONLY (collected source
/// content and recorded change history; never memory claims).
///
/// Enforces project membership, `Action::Search`, caller `source_scope`,
/// project excludes, item relevance, and private Slack DM boundaries.
pub async fn search_references(
    State(state): State<AppState>,
    caller: Caller,
    axum::extract::Path(project_id): axum::extract::Path<Uuid>,
    Json(req): Json<ReferenceSearchRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let project = ProjectId::from_uuid(project_id);
    state
        .authorize(
            &caller,
            Some(project),
            korestra_domain::authz::Action::Search,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err(no_database());
    };
    let project_ok = state
        .projects
        .get_project(caller.context.tenant_id, project)
        .await
        .ok()
        .flatten()
        .is_some();
    if !project_ok {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "project_not_found"})),
        ));
    }
    if req.query.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "empty_query"})),
        ));
    }
    if req.limit == 0 || req.limit > 50 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "limit_out_of_range"})),
        ));
    }
    if let Some(kind) = req.entry_kind.as_deref() {
        if !matches!(kind, "content" | "history") {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_entry_kind",
                    "detail": "entry_kind must be 'content' or 'history'"
                })),
            ));
        }
    }

    let tenant = *caller.context.tenant_id.as_uuid();
    let scope = state.source_scope(&caller, project).await?;

    // Best-effort catch-up of recently collected revisions before searching.
    let _ = crate::reference_index::index_pending(&pool, &state.evidence, tenant, project_id, 200)
        .await;
    crate::rag::sync_new_references(&pool, tenant, project_id, 200).await;

    // Never expose kept Slack DMs via reference search in shared mode; in local
    // mode respect the project's Slack DM setting.
    let private_slack = if state.shared.is_some() {
        false
    } else {
        korestra_storage::sources::slack_dms(&pool, caller.context.tenant_id, project)
            .await
            .map(|(_, with_dms)| with_dms > 0)
            .unwrap_or(false)
    };

    // Over-fetch slightly when caller filters by provider/entry_kind or when
    // excludes are configured so the final page stays full.
    let fetch_cap = ((req.limit as usize) * 3).clamp(30, 150);
    let hits = crate::rag::search_references_hybrid(
        &pool,
        scope.as_ref(),
        tenant,
        project_id,
        Some(*caller.context.principal_id.as_uuid()),
        &req.query,
        fetch_cap,
        private_slack,
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "reference_search_failed", "detail": e.to_string()})),
        )
    })?;

    // Apply project excludes using the stored evidence record.
    let excludes = crate::excludes::Excludes::load(&pool, tenant, project_id)
        .await
        .unwrap_or_default();
    let hits = if excludes.is_empty() || hits.is_empty() {
        hits
    } else {
        let rev_ids: Vec<Uuid> = hits.iter().map(|h| h.revision_id).collect();
        let rows: Vec<(Uuid, Option<String>)> = sqlx::query_as(
            "SELECT id, object_ref FROM source_revisions
              WHERE tenant_id = $1 AND project_id = $2 AND id = ANY($3)",
        )
        .bind(tenant)
        .bind(project_id)
        .bind(&rev_ids)
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
        let records: std::collections::BTreeMap<Uuid, serde_json::Value> = rows
            .into_iter()
            .map(|(id, object)| {
                let record = object
                    .and_then(|o| state.evidence.get_by_str(&o).ok())
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or(serde_json::Value::Null);
                (id, record)
            })
            .collect();
        let null = serde_json::Value::Null;
        hits.into_iter()
            .filter(|h| {
                !excludes.kept_excluded(
                    &h.provider,
                    &h.item_ref,
                    records.get(&h.revision_id).unwrap_or(&null),
                )
            })
            .collect()
    };

    let provider_filter = req
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let kind_filter = req.entry_kind.as_deref();

    let items: Vec<serde_json::Value> = hits
        .into_iter()
        .filter(|h| {
            provider_filter
                .as_deref()
                .is_none_or(|p| h.provider.eq_ignore_ascii_case(p))
                && kind_filter.is_none_or(|k| h.entry_kind == k)
        })
        .take(req.limit as usize)
        .map(|h| {
            serde_json::json!({
                "revision_id": h.revision_id,
                "source_id": h.source_id,
                "item_ref": h.item_ref,
                "provider": h.provider,
                "source_name": h.source_name,
                "entry_kind": h.entry_kind,
                "actor": h.actor,
                "occurred_at": h.occurred_at,
                "body": h.body,
            })
        })
        .collect();

    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "items": items,
            "count": items.len(),
            "scope": "references_only",
        })),
    ))
}
