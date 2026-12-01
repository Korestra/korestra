// SPDX-License-Identifier: Apache-2.0
//! Rebuild memory:
//! "withdraw
//! and rewrite memory … wipe out project memory and start from fresh by
//! reading from RAG and also from live sources."
//!
//! 1. Refused while an agent run, a reading pass or a submitted batch holds
//!    the project, and (on the HTTP path) when no model is configured —
//!    nothing is withdrawn then.
//! 2. One transaction: every current statement gets a withdrawn history
//!    version (earlier versions stay), every open or unread proposal is closed
//!    as `rebuilt` (a person's rejections stay in force: they are decisions,
//!    not memory), the project's references are cleared (the evidence ledger
//!    keeps every item), the model's relevance verdicts are cleared, the
//!    memory document starts from nothing, and the rebuild is recorded.
//! 3. The project agent runs afresh (no notes from earlier runs): it reads
//!    the sources live, keeps references again and proposes memory, which is
//!    published by the usual rules; the memory document follows.

use std::path::PathBuf;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Serialize;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use korestra_domain::RequestContext;
use korestra_model::ModelService;

use crate::caller::{ApiError, Caller};
use crate::project_agent::{run_project_agent, RunOptions};
use crate::AppState;

/// What the rebuild's agent run is told.
pub const REBUILD_INSTRUCTION: &str = "The owner withdrew the project memory and cleared the \
references: start from nothing. Read the project's sources afresh, keep as references what \
matters, and propose the project memory again.";

#[derive(Debug, thiserror::Error)]
pub enum RebuildError {
    /// Something else is working on the project; nothing was withdrawn.
    #[error("{0}")]
    Busy(String),
    #[error("the project does not exist")]
    NoProject,
    #[error("the project is deleted")]
    Deleted,
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
}

/// What a rebuild did, as recorded in `memory_rebuilds`.
#[derive(Debug, Default, Clone, Serialize)]
pub struct RebuildReport {
    pub id: Uuid,
    /// reading | done | failed
    pub status: String,
    pub statements_withdrawn: usize,
    pub proposals_closed: usize,
    /// References (items the agent had kept) cleared from the index.
    pub references_cleared: usize,
    /// The agent run that read the sources again.
    pub agent_run: Option<Uuid>,
    pub read_items: usize,
    pub published: usize,
    pub conflicts: usize,
    pub detail: String,
    /// The memory document after the last rewrite.
    pub memory: Option<String>,
}

/// Steps 1–2: withdraw and reset. Returns the recorded rebuild in state
/// `reading`.
pub async fn begin(
    pool: &PgPool,
    context: RequestContext,
    project: Uuid,
    folder: Option<PathBuf>,
) -> Result<RebuildReport, RebuildError> {
    let tenant = *context.tenant_id.as_uuid();
    let actor = *context.principal_id.as_uuid();
    let name: Option<String> =
        sqlx::query_scalar("SELECT name FROM projects WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(project)
            .fetch_optional(pool)
            .await?;
    let name = name.ok_or(RebuildError::NoProject)?;
    let deleted: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM project_lifecycle
                         WHERE tenant_id = $1 AND project_id = $2 AND state = 'deleted')",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await?;
    if deleted {
        return Err(RebuildError::Deleted);
    }
    let applying: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM review_submissions
                         WHERE tenant_id = $1 AND project_id = $2
                           AND status IN ('queued', 'applying'))",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await?;
    if applying {
        return Err(RebuildError::Busy(
            "your last Submit is still being applied; rebuild when it has finished".into(),
        ));
    }
    let running: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM memory_rebuilds
                         WHERE tenant_id = $1 AND project_id = $2 AND status = 'reading')",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await?;
    if running {
        return Err(RebuildError::Busy(
            "a rebuild of this project is already running".into(),
        ));
    }
    if let Some(reason) = crate::rag::conversion_lock_reason(pool, tenant, project).await {
        return Err(RebuildError::Busy(reason));
    }

    // The project's reading lock, so no pass reads while memory is reset.
    let mut lock = pool.acquire().await?.detach();
    let (k1, k2) = crate::pipeline::project_lock_key(project);
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, $2)")
        .bind(k1)
        .bind(k2)
        .fetch_one(&mut lock)
        .await?;
    if !got {
        return Err(RebuildError::Busy(
            concat!(
                korestra_domain::product!(),
                " is reading this project's sources right now; rebuild when that pass has \
             finished"
            )
            .into(),
        ));
    }
    let result = reset(pool, tenant, project, actor, &name, folder.as_deref()).await;
    let _ = sqlx::query("SELECT pg_advisory_unlock($1, $2)")
        .bind(k1)
        .bind(k2)
        .execute(&mut lock)
        .await;
    result
}

async fn reset(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    actor: Uuid,
    name: &str,
    folder: Option<&std::path::Path>,
) -> Result<RebuildReport, RebuildError> {
    let mut report = RebuildReport {
        id: Uuid::new_v4(),
        status: "reading".into(),
        ..Default::default()
    };
    let mut tx = pool.begin().await?;

    // Every current statement: a new, withdrawn version. History is appended,
    // never rewritten.
    let withdrawn: Vec<(Uuid, String)> = sqlx::query_as(
        r#"
        WITH latest AS (
            SELECT DISTINCT ON (claim_id) *
              FROM claim_history
             WHERE tenant_id = $1 AND project_id = $2
             ORDER BY claim_id, claim_version DESC
        )
        INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version,
                                   subject, predicate, object_value, kind, modality,
                                   scope, review_status, lifecycle, dispute, support,
                                   effective_from, effective_to, known_at, recorded_by,
                                   evidence_revision_ids, statement, created_at)
        SELECT tenant_id, project_id, claim_id, claim_version + 1,
               subject, predicate, object_value, kind, modality,
               scope, review_status, 'deprecated', dispute, 'withdrawn',
               effective_from, effective_to, NOW(), $3,
               evidence_revision_ids, statement, NOW()
          FROM latest
         WHERE lifecycle = 'current' AND review_status IN ('approved', 'pending')
        RETURNING claim_id, review_status
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(actor)
    .fetch_all(&mut *tx)
    .await?;
    report.statements_withdrawn = withdrawn.iter().filter(|(_, s)| s == "approved").count();
    let claim_ids: Vec<Uuid> = withdrawn.iter().map(|(id, _)| *id).collect();
    sqlx::query(
        "UPDATE claims SET status = 'withdrawn', updated_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND id = ANY ($3)",
    )
    .bind(tenant)
    .bind(project)
    .bind(&claim_ids)
    .execute(&mut *tx)
    .await?;

    // Every item that still needed someone: closed as rebuilt. Not a
    // rejection, so the statement may come back from the sources.
    let closed: Vec<Uuid> = sqlx::query_scalar(
        r#"
        UPDATE proposals
           SET status = 'resolved', proposal_version = proposal_version + 1,
               acknowledged_at = COALESCE(acknowledged_at, NOW()),
               payload = CASE WHEN payload IS NULL THEN NULL ELSE
                         jsonb_set(jsonb_set(jsonb_set(payload,
                             '{status}', '"resolved"'),
                             '{disposition}', '"rebuilt"'),
                             '{proposal_version}', to_jsonb(proposal_version + 1)) END,
               updated_at = NOW()
         WHERE tenant_id = $1 AND project_id = $2
           AND (status = 'open' OR (status = 'approved' AND acknowledged_at IS NULL
                                     AND auto_published_at IS NOT NULL))
        RETURNING id
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(&mut *tx)
    .await?;
    report.proposals_closed = closed.len();
    let mut decided: Vec<Uuid> = closed.clone();
    decided.extend(claim_ids.iter().copied());
    decided.sort();
    decided.dedup();
    sqlx::query(
        "INSERT INTO review_decisions (tenant_id, project_id, proposal_id, id,
                                       proposal_version, actor_id, action, rationale, decided_at)
         SELECT tenant_id, project_id, id, gen_random_uuid(), proposal_version, $3,
                'rebuild', 'memory rebuilt from the project''s sources', NOW()
           FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND id = ANY ($4)",
    )
    .bind(tenant)
    .bind(project)
    .bind(actor)
    .bind(&decided)
    .execute(&mut *tx)
    .await?;

    // The references go: the agent decides afresh what to keep. The
    // evidence ledger keeps every item it ever stored.
    let cleared = sqlx::query("DELETE FROM agent_kept WHERE tenant_id = $1 AND project_id = $2")
        .bind(tenant)
        .bind(project)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    report.references_cleared = cleared as usize;
    sqlx::query("DELETE FROM reference_entries WHERE tenant_id = $1 AND project_id = $2")
        .bind(tenant)
        .bind(project)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM reference_index_state WHERE tenant_id = $1 AND project_id = $2")
        .bind(tenant)
        .bind(project)
        .execute(&mut *tx)
        .await?;

    // Judged afresh; what the owner linked stays theirs.
    sqlx::query(
        "DELETE FROM item_relevance WHERE tenant_id = $1 AND project_id = $2
            AND decided_by = 'model'",
    )
    .bind(tenant)
    .bind(project)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM set_aside_places WHERE tenant_id = $1 AND project_id = $2
            AND decided_by = 'model'",
    )
    .bind(tenant)
    .bind(project)
    .execute(&mut *tx)
    .await?;

    // The memory document starts from nothing.
    let placeholder = format!(
        "# {name}\n\nMemory is being rebuilt from the project's sources (started {}).\n",
        chrono::Utc::now().format("%Y-%m-%d %H:%M UTC")
    );
    sqlx::query(
        "INSERT INTO memory_documents (tenant_id, project_id, version, content, claim_count,
                                       model, submission_id, notes, created_at)
         SELECT $1, $2, COALESCE(max(version), 0) + 1, $3, 0, NULL, NULL,
                '[\"memory rebuild started\"]'::jsonb, NOW()
           FROM memory_documents WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(tenant)
    .bind(project)
    .bind(&placeholder)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO memory_rebuilds (tenant_id, project_id, id, requested_by, requested_at,
                                      status, statements_withdrawn, proposals_closed,
                                      references_cleared)
         VALUES ($1, $2, $3, $4, NOW(), 'reading', $5, $6, $7)",
    )
    .bind(tenant)
    .bind(project)
    .bind(report.id)
    .bind(actor)
    .bind(report.statements_withdrawn as i32)
    .bind(report.proposals_closed as i32)
    .bind(report.references_cleared as i32)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    if let Some(folder) = folder {
        let _ = std::fs::create_dir_all(folder)
            .and_then(|_| std::fs::write(folder.join("MEMORY.md"), &placeholder));
    }
    Ok(report)
}

async fn save(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    r: &RebuildReport,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE memory_rebuilds
            SET status = $4, read_items = $5, published = $6, conflicts = $7, detail = $8,
                agent_run = $9,
                finished_at = CASE WHEN $4 = 'reading' THEN NULL ELSE NOW() END
          WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(r.id)
    .bind(&r.status)
    .bind(r.read_items as i32)
    .bind(r.published as i32)
    .bind(r.conflicts as i32)
    .bind(&r.detail)
    .bind(r.agent_run)
    .execute(pool)
    .await?;
    Ok(())
}

/// Step 3: the project agent reads the sources afresh.
#[allow(clippy::too_many_arguments)]
pub async fn read_again(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    model: &ModelService,
    model_name: &str,
    live: Option<&dyn crate::live::LiveSources>,
    context: RequestContext,
    project: Uuid,
    mut report: RebuildReport,
    mut opts: RunOptions,
) -> RebuildReport {
    let tenant = *context.tenant_id.as_uuid();
    opts.trigger = "rebuild";
    opts.instruction = Some(REBUILD_INSTRUCTION.to_string());
    opts.fresh_start = true;
    match run_project_agent(
        pool, evidence, model, model_name, live, context, project, opts,
    )
    .await
    {
        Ok(run) => {
            report.agent_run = Some(run.id);
            report.read_items = run.references_stored;
            report.published = run.published;
            report.conflicts = run.conflicts;
            report.memory = run.memory.clone();
            report.status = if run.status == "failed" {
                "failed"
            } else {
                "done"
            }
            .into();
            report.detail = format!(
                "the agent kept {} reference(s), proposed {} statement(s): {} published, {} \
                 conflict(s) wait in Review ({}){}",
                run.references_stored,
                run.proposals,
                run.published,
                run.conflicts,
                run.status,
                run.error
                    .as_deref()
                    .map(|e| format!(" — {e}"))
                    .unwrap_or_default()
            );
        }
        Err(e) => {
            report.status = "failed".into();
            report.detail = format!("the agent did not run: {e}");
        }
    }
    // Nothing was published (only conflicts, or nothing to say): the
    // document still says what memory holds now.
    if report.memory.is_none() {
        report.memory = Some(
            crate::memory::refresh_after_publication(pool, model, model_name, tenant, project)
                .await,
        );
    }
    let _ = save(pool, tenant, project, &report).await;
    report
}

/// The whole rebuild, in the caller's task (CLI, tests).
#[allow(clippy::too_many_arguments)]
pub async fn rebuild_memory(
    pool: &PgPool,
    evidence: &korestra_storage::EvidenceStore,
    model: &ModelService,
    model_name: &str,
    live: Option<&dyn crate::live::LiveSources>,
    context: RequestContext,
    project: Uuid,
    opts: RunOptions,
) -> Result<RebuildReport, RebuildError> {
    let started = begin(pool, context, project, None).await?;
    Ok(read_again(
        pool, evidence, model, model_name, live, context, project, started, opts,
    )
    .await)
}

/// A rebuild left `reading` by a stopped service: say so. The items it reset
/// are read by the worker as usual.
pub async fn close_interrupted(pool: &PgPool) {
    let _ = sqlx::query(concat!(
        "UPDATE memory_rebuilds
            SET status = 'failed', finished_at = NOW(),
                detail = 'interrupted: ",
        korestra_domain::product!(),
        " stopped during the rebuild; the collection worker \
                          reads what was left'
          WHERE status = 'reading'"
    ))
    .execute(pool)
    .await;
}

// ---------------------------------------------------------------------------
// HTTP surface
// ---------------------------------------------------------------------------

fn unavailable(error: &str, detail: String) -> ApiError {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({"error": error, "detail": detail})),
    )
}

/// `POST /api/v1/projects/{id}/memory/rebuild`: withdraw, reset and re-read
/// now; read again in the background. `202` with what was withdrawn.
pub async fn start_rebuild(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let project = korestra_domain::ProjectId::from_uuid(project_id);
    state
        .authorize(
            &caller,
            Some(project),
            korestra_domain::authz::Action::ApproveRelease,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err(unavailable(
            "ledger_unavailable",
            "no database is connected".into(),
        ));
    };
    // Nothing is withdrawn unless it can be rebuilt.
    let (model, settings) = match crate::llm::extraction_model().await {
        Ok(Some(m)) => m,
        Ok(None) => {
            return Err(unavailable(
                "model_not_configured",
                "no model is set for this project: set one on its Settings → Model; nothing \
                 was withdrawn"
                    .into(),
            ))
        }
        Err(e) => return Err(unavailable("model_misconfigured", e)),
    };
    let folder = crate::inbox::project_folder(&state, project_id);
    let started = match begin(&pool, caller.context, project_id, folder).await {
        Ok(r) => r,
        Err(RebuildError::Busy(why)) => {
            return Err((
                StatusCode::CONFLICT,
                Json(serde_json::json!({"error": "busy", "detail": why})),
            ))
        }
        Err(RebuildError::NoProject | RebuildError::Deleted) => {
            return Err((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "project_not_found"})),
            ))
        }
        Err(RebuildError::Db(e)) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "rebuild_failed", "detail": e.to_string()})),
            ))
        }
    };
    let evidence = state.evidence.clone();
    let context = caller.context;
    let model_name = settings.model.clone();
    let shared = state.shared.is_some();
    let shown = started.clone();
    crate::settings::spawn(async move {
        let live = crate::live::LiveConnectors::fresh(context.tenant_id).await;
        let mut opts = RunOptions::from_env("rebuild", shared);
        // A rebuild reads more than a daily run.
        opts.max_steps = opts.max_steps.saturating_mul(2);
        read_again(
            &pool,
            &evidence,
            &model,
            &model_name,
            Some(&live),
            context,
            project_id,
            started,
            opts,
        )
        .await;
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(
            serde_json::json!({"started": true, "rebuild": shown, "model": crate::llm::display_name(&settings.model)}),
        ),
    ))
}

/// `GET /api/v1/projects/{id}/memory/rebuild`: the latest rebuild, if any.
pub async fn rebuild_status(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project = korestra_domain::ProjectId::from_uuid(project_id);
    state
        .authorize(
            &caller,
            Some(project),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let Some(pool) = state.pg.clone() else {
        return Err(unavailable(
            "ledger_unavailable",
            "no database is connected".into(),
        ));
    };
    let row = sqlx::query(
        "SELECT id, status, statements_withdrawn, proposals_closed, references_cleared,
                agent_run, read_items, published, conflicts, detail, requested_at, finished_at
           FROM memory_rebuilds WHERE tenant_id = $1 AND project_id = $2
          ORDER BY requested_at DESC LIMIT 1",
    )
    .bind(caller.context.tenant_id.as_uuid())
    .bind(project_id)
    .fetch_optional(&pool)
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "status_failed", "detail": e.to_string()})),
        )
    })?;
    let last = row.map(|r| {
        serde_json::json!({
            "id": r.get::<Uuid, _>("id"),
            "status": r.get::<String, _>("status"),
            "statements_withdrawn": r.get::<i32, _>("statements_withdrawn"),
            "proposals_closed": r.get::<i32, _>("proposals_closed"),
            "references_cleared": r.get::<i32, _>("references_cleared"),
            "agent_run": r.get::<Option<Uuid>, _>("agent_run"),
            "read_items": r.get::<i32, _>("read_items"),
            "published": r.get::<i32, _>("published"),
            "conflicts": r.get::<i32, _>("conflicts"),
            "detail": r.get::<String, _>("detail"),
            "requested_at": r.get::<chrono::DateTime<chrono::Utc>, _>("requested_at"),
            "finished_at": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("finished_at"),
        })
    });
    let running = last.as_ref().is_some_and(|l| l["status"] == "reading");
    Ok(Json(serde_json::json!({"running": running, "last": last})))
}
