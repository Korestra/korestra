// SPDX-License-Identifier: Apache-2.0
//! Project-agent HTTP routes, background run spawning, and interrupted-run cleanup.

use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::*;

// ---------------------------------------------------------------------------
// HTTP surface
// ---------------------------------------------------------------------------

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;

use crate::caller::{ApiError, Caller};
use crate::AppState;

fn refusal(code: StatusCode, error: &str, detail: String) -> ApiError {
    (code, Json(json!({"error": error, "detail": detail})))
}

/// Whether a run holds the project now (this process or another).
pub async fn is_running(pool: &PgPool, project: Uuid) -> bool {
    let (k1, k2) = crate::pipeline::project_lock_key(project);
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE locktype = 'advisory' AND granted AND objsubid = 2
                           AND database = (SELECT oid FROM pg_database
                                            WHERE datname = current_database())
                           AND classid::bigint = $1 AND objid::bigint = $2)",
    )
    .bind(i64::from(k1 as u32))
    .bind(i64::from(k2 as u32))
    .fetch_one(pool)
    .await
    .unwrap_or(false)
}

/// Start a run in the background: the model from the environment, the
/// project's own tools. `Ok(None)` when one is running already.
pub async fn spawn_run(
    state: &AppState,
    context: RequestContext,
    project: Uuid,
    trigger: &'static str,
    instruction: Option<String>,
) -> Result<Option<String>, ApiError> {
    let Some(pool) = state.pg.clone() else {
        return Err(refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "no database is connected".into(),
        ));
    };
    // Archiving stops the agent: a run is not started for an archived project.
    let lifecycle = korestra_storage::lifecycle::ProjectLifecycleService::new(pool.clone())
        .state(
            context.tenant_id,
            korestra_domain::ProjectId::from_uuid(project),
        )
        .await;
    if matches!(
        lifecycle,
        Ok(korestra_storage::lifecycle::LifecycleState::Archived)
    ) {
        return Err(refusal(
            StatusCode::CONFLICT,
            "project_archived",
            "this project is archived: unarchive it on Settings → Archive or delete to run its \
             agent"
                .into(),
        ));
    }
    if let Some(reason) =
        crate::rag::conversion_lock_reason(&pool, *context.tenant_id.as_uuid(), project).await
    {
        return Err(refusal(StatusCode::CONFLICT, "rag_converting", reason));
    }
    let (model, settings) = match crate::llm::extraction_model().await {
        Ok(Some(m)) => m,
        Ok(None) => {
            return Err(refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "model_not_configured",
                "no model is set for this project: set one on its Settings → Model".into(),
            ))
        }
        Err(e) => {
            return Err(refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "model_misconfigured",
                e,
            ))
        }
    };
    if is_running(&pool, project).await {
        return Ok(None);
    }
    let evidence = state.evidence.clone();
    let shared = state.shared.is_some();
    // What the screen says the run reads with: the model's name for people.
    let model_name = crate::llm::display_name(&settings.model);
    crate::settings::spawn(async move {
        let live = crate::live::LiveConnectors::fresh(context.tenant_id).await;
        let mut opts = RunOptions::from_env(trigger, shared);
        opts.instruction = instruction;
        opts.notifier = Some(if shared {
            std::sync::Arc::new(crate::notify::InAppOnly::new(
                "off (shared mode: in-app only)",
            ))
        } else {
            crate::notify::notifier_from_env()
        });
        let r = run_project_agent(
            crate::RunCtx {
                pool: &pool,
                evidence: &evidence,
                model: &model,
                model_name: &settings.model,
                live: Some(&live),
                context,
                project,
            },
            opts,
        )
        .await;
        eprintln!(
            "{}",
            crate::agent_worker::describe_run(&project.to_string(), &r.map_err(|e| e.to_string()))
        );
    });
    Ok(Some(model_name))
}

/// `POST /api/v1/projects/{id}/agent/run`: run the project agent now.
pub async fn start_agent_run(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ProposeClaim,
        )
        .await?;
    match spawn_run(&state, caller.context, project_id, "manual", None).await? {
        Some(model) => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"started": true, "running": true, "model": model})),
        )),
        None => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"started": false, "running": true})),
        )),
    }
}

/// `POST /api/v1/projects/{id}/conflicts/verify`: "Check conflicts again" —
/// a run told to look for the answer to every open conflict.
pub async fn verify_conflicts(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ProposeClaim,
        )
        .await?;
    match spawn_run(
        &state,
        caller.context,
        project_id,
        "verify",
        Some(VERIFY_INSTRUCTION.into()),
    )
    .await?
    {
        Some(model) => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"started": true, "running": true, "model": model})),
        )),
        None => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"started": false, "running": true,
                        "detail": "a run is already going for this project"})),
        )),
    }
}

/// The longest instruction the owner may give (each field).
pub const MAX_INSTRUCTION_CHARS: usize = 4_000;

#[derive(Debug, serde::Deserialize)]
pub struct InstructionsRequest {
    #[serde(default)]
    pub always: Option<String>,
    #[serde(default)]
    pub next: Option<String>,
}

/// `GET /api/v1/projects/{id}/agent/instructions`
pub async fn get_instructions(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let pool = state.pg.clone().ok_or_else(|| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "no database is connected".into(),
        )
    })?;
    instructions_json(&pool, *caller.context.tenant_id.as_uuid(), project_id)
        .await
        .map(Json)
}

async fn instructions_json(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Value, ApiError> {
    let row: Option<(String, String, Option<chrono::DateTime<chrono::Utc>>)> = sqlx::query_as(
        "SELECT agent_instructions_always, agent_instructions_next, agent_instructions_next_at
           FROM projects WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(project)
    .fetch_optional(pool)
    .await
    .map_err(|e| crate::caller::internal_error("instructions_failed", e))?;
    let (always, next, next_at) = row.ok_or_else(|| {
        refusal(
            StatusCode::NOT_FOUND,
            "project_not_found",
            "no such project".into(),
        )
    })?;
    Ok(
        json!({"always": always, "next": next, "next_set_at": next_at,
              "max_chars": MAX_INSTRUCTION_CHARS}),
    )
}

/// `PUT /api/v1/projects/{id}/agent/instructions` `{"always": "…", "next": "…"}`
/// — either may be left out to keep it; an empty string clears it.
pub async fn put_instructions(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
    Json(req): Json<InstructionsRequest>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ManageSources,
        )
        .await?;
    let pool = state.pg.clone().ok_or_else(|| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "no database is connected".into(),
        )
    })?;
    for text in [&req.always, &req.next].into_iter().flatten() {
        if text.trim().chars().count() > MAX_INSTRUCTION_CHARS {
            return Err(refusal(
                StatusCode::UNPROCESSABLE_ENTITY,
                "instructions_too_long",
                format!("each instruction is at most {MAX_INSTRUCTION_CHARS} characters"),
            ));
        }
    }
    let tenant = *caller.context.tenant_id.as_uuid();
    let fail = |e: sqlx::Error| crate::caller::internal_error("instructions_failed", e);
    if let Some(always) = &req.always {
        sqlx::query(
            "UPDATE projects SET agent_instructions_always = $3, updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant)
        .bind(project_id)
        .bind(always.trim())
        .execute(&pool)
        .await
        .map_err(fail)?;
    }
    if let Some(next) = &req.next {
        sqlx::query(
            "UPDATE projects SET agent_instructions_next = $3,
                                 agent_instructions_next_at = CASE WHEN $3 = '' THEN NULL ELSE NOW() END,
                                 updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant)
        .bind(project_id)
        .bind(next.trim())
        .execute(&pool)
        .await
        .map_err(fail)?;
    }
    instructions_json(&pool, tenant, project_id).await.map(Json)
}

/// `GET /api/v1/projects/{id}/agent/runs`: the recent runs, and the steps of
/// the latest.
pub async fn list_agent_runs(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err(refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "no database is connected".into(),
        ));
    };
    let fail = |e: sqlx::Error| crate::caller::internal_error("runs_failed", e);
    let tenant = *caller.context.tenant_id.as_uuid();
    let rows = sqlx::query(
        "SELECT id, trigger, status, model, search_mode, model_calls, tool_calls,
                references_stored, proposals, published, conflicts, set_aside, compactions,
                context_peak, summary, notes, error, started_at, finished_at,
                input_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
                cost_usd::float8 AS cost_usd, price_source, context
           FROM agent_runs WHERE tenant_id = $1 AND project_id = $2
          ORDER BY started_at DESC LIMIT 20",
    )
    .bind(tenant)
    .bind(project_id)
    .fetch_all(&pool)
    .await
    .map_err(fail)?;
    let runs: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id"),
                "trigger": r.get::<String, _>("trigger"),
                "status": r.get::<String, _>("status"),
                "model": r.get::<Option<String>, _>("model"),
                "search_mode": r.get::<String, _>("search_mode"),
                "model_calls": r.get::<i32, _>("model_calls"),
                "tool_calls": r.get::<i32, _>("tool_calls"),
                "references_stored": r.get::<i32, _>("references_stored"),
                "proposals": r.get::<i32, _>("proposals"),
                "published": r.get::<i32, _>("published"),
                "conflicts": r.get::<i32, _>("conflicts"),
                "set_aside": r.get::<i32, _>("set_aside"),
                "compactions": r.get::<i32, _>("compactions"),
                "context_peak": r.get::<i32, _>("context_peak"),
                // How full its context is (now, while it runs; at its last
                // step after).
                "context": r.get::<Option<Value>, _>("context"),
                "summary": r.get::<String, _>("summary"),
                "notes": r.get::<String, _>("notes"),
                "error": r.get::<Option<String>, _>("error"),
                "started_at": r.get::<chrono::DateTime<chrono::Utc>, _>("started_at"),
                "finished_at": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("finished_at"),
                "input_tokens": r.get::<i64, _>("input_tokens"),
                "cache_read_tokens": r.get::<i64, _>("cache_read_tokens"),
                "cache_write_tokens": r.get::<i64, _>("cache_write_tokens"),
                "output_tokens": r.get::<i64, _>("output_tokens"),
                "cost_usd": r.get::<Option<f64>, _>("cost_usd"),
                "price_source": r.get::<String, _>("price_source"),
            })
        })
        .collect();
    let steps: Vec<Value> = match rows.first() {
        Some(latest) => sqlx::query(
            "SELECT n, kind, tool, detail, outcome, at FROM agent_steps
              WHERE tenant_id = $1 AND project_id = $2 AND run_id = $3 ORDER BY n",
        )
        .bind(tenant)
        .bind(project_id)
        .bind(latest.get::<Uuid, _>("id"))
        .fetch_all(&pool)
        .await
        .map_err(fail)?
        .iter()
        .map(|s| {
            json!({
                "n": s.get::<i32, _>("n"),
                "kind": s.get::<String, _>("kind"),
                "tool": s.get::<String, _>("tool"),
                "detail": s.get::<String, _>("detail"),
                "outcome": s.get::<String, _>("outcome"),
                "at": s.get::<chrono::DateTime<chrono::Utc>, _>("at"),
            })
        })
        .collect(),
        None => vec![],
    };
    let lock_reason = crate::rag::conversion_lock_reason(&pool, tenant, project_id).await;
    Ok(Json(json!({
        "running": is_running(&pool, project_id).await,
        "rag_locked": lock_reason.is_some(),
        "rag_lock_reason": lock_reason,
        "runs": runs,
        "latest_steps": steps,
    })))
}

/// Runs a stopped process left `running`.
pub async fn close_interrupted(pool: &PgPool) {
    let _ = sqlx::query(concat!(
        "UPDATE agent_runs SET status = 'failed', finished_at = NOW(),
                error = 'interrupted: ",
        korestra_domain::product!(),
        " stopped during the run'
          WHERE status = 'running'"
    ))
    .execute(pool)
    .await;
}
