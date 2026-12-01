// SPDX-License-Identifier: Apache-2.0
//! The morning brief: what changed in a
//! project since the person last read its brief, or in the last 24 hours —
//! the sources that changed, statements added and withdrawn, conflicts
//! waiting for an answer, watched places the agent has not read, and agent
//! errors with the Activity view's fix.
//!
//! Read from the ledger alone. No model is called: the brief is a list of
//! facts, not a summary.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use korestra_domain::{ProjectId, RequestContext};
use korestra_storage::answer::AnswerService;
use korestra_storage::policy::SourceScope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::activity::{explain, Explained};
use crate::caller::{ApiError, Caller};
use crate::AppState;

/// How far back a first brief (or `?hours=`) looks by default.
pub const DEFAULT_HOURS: i64 = 24;
/// The most hours `?hours=` may ask for.
const MAX_HOURS: i64 = 24 * 31;
/// At most this many rows per list; the totals say how many there were.
const LIST_LIMIT: i64 = 100;

#[derive(Debug, Clone, Serialize)]
pub struct ChangedSource {
    pub source_id: Uuid,
    pub provider: String,
    pub name: String,
    /// Items recorded from it in the period.
    pub new_items: i64,
    pub last_item_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BriefStatement {
    pub claim_id: Uuid,
    pub statement: String,
    pub kind: String,
    pub at: DateTime<Utc>,
    /// For a withdrawn one: `withdrawn` | `replaced`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub how: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BriefFailure {
    /// What failed, in words (an agent run, a source, a step).
    pub what: String,
    pub at: DateTime<Utc>,
    pub error: String,
    pub explained: Explained,
}

#[derive(Debug, Clone, Serialize)]
pub struct Brief {
    pub project_id: Uuid,
    pub generated_at: DateTime<Utc>,
    pub since: DateTime<Utc>,
    /// `last_brief` (the person's mark) | `24h` (none yet) | `hours` (asked).
    pub since_kind: String,
    pub sources: Vec<ChangedSource>,
    pub added: Vec<BriefStatement>,
    pub added_total: i64,
    pub withdrawn: Vec<BriefStatement>,
    pub conflicts: Vec<Value>,
    pub watched_not_read: Vec<Value>,
    pub errors: Vec<BriefFailure>,
    /// Always false: the brief is read from the ledger.
    pub model_used: bool,
}

/// Where the caller's next brief starts: their mark, or `None`.
pub async fn last_mark(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT seen_at FROM brief_marks
          WHERE tenant_id = $1 AND project_id = $2 AND principal_id = $3",
    )
    .bind(context.tenant_id.as_uuid())
    .bind(project.as_uuid())
    .bind(context.principal_id.as_uuid())
    .fetch_optional(pool)
    .await
}

/// The caller has read the brief generated at `at`: the next one starts
/// there. A mark never moves back, and never past now.
pub async fn mark_seen(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    at: DateTime<Utc>,
) -> Result<DateTime<Utc>, sqlx::Error> {
    let at = at.min(Utc::now());
    sqlx::query_scalar(
        "INSERT INTO brief_marks (tenant_id, project_id, principal_id, seen_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (tenant_id, project_id, principal_id)
         DO UPDATE SET seen_at = GREATEST(brief_marks.seen_at, EXCLUDED.seen_at)
         RETURNING seen_at",
    )
    .bind(context.tenant_id.as_uuid())
    .bind(project.as_uuid())
    .bind(context.principal_id.as_uuid())
    .bind(at)
    .fetch_one(pool)
    .await
}

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("delivery: {0}")]
    Answer(#[from] korestra_storage::answer::AnswerError),
}

/// The brief for `context` in `project`. `hours` forces "the last N hours";
/// otherwise it starts at the person's mark, or 24 hours ago. `scope` is the
/// caller's source scope in shared mode (statements outside it are left out).
pub async fn build(
    pool: &PgPool,
    context: RequestContext,
    project: ProjectId,
    scope: Option<SourceScope>,
    hours: Option<i64>,
) -> Result<Brief, BuildError> {
    let now = Utc::now();
    let (since, since_kind) = match hours {
        Some(h) => (now - Duration::hours(h.clamp(1, MAX_HOURS)), "hours"),
        None => match last_mark(pool, context, project).await? {
            Some(at) => (at, "last_brief"),
            None => (now - Duration::hours(DEFAULT_HOURS), "24h"),
        },
    };
    let (tenant, pid) = (*context.tenant_id.as_uuid(), *project.as_uuid());
    let readable_sources: Option<Vec<Uuid>> = scope.as_ref().map(|s| s.sources.clone());

    let sources = changed_sources(pool, tenant, pid, since, readable_sources.as_deref()).await?;

    let answers = match scope.clone() {
        Some(s) => AnswerService::new(pool.clone()).with_scope(s),
        None => AnswerService::new(pool.clone()),
    };
    let (added_all, withdrawn_all) = statements(pool, tenant, pid, since).await?;
    let ids: Vec<Uuid> = added_all
        .iter()
        .chain(withdrawn_all.iter())
        .map(|s| s.claim_id)
        .collect();
    let deliverable = answers.deliverable_claims(&context, project, &ids).await?;
    let added: Vec<BriefStatement> = added_all
        .into_iter()
        .filter(|s| deliverable.contains(&s.claim_id))
        .collect();
    let withdrawn: Vec<BriefStatement> = withdrawn_all
        .into_iter()
        .filter(|s| deliverable.contains(&s.claim_id))
        .take(LIST_LIMIT as usize)
        .collect();
    let added_total = added.len() as i64;
    let added: Vec<BriefStatement> = added.into_iter().take(LIST_LIMIT as usize).collect();

    Ok(Brief {
        project_id: pid,
        generated_at: now,
        since,
        since_kind: since_kind.into(),
        sources,
        added,
        added_total,
        withdrawn,
        conflicts: open_conflicts(pool, tenant, pid).await?,
        watched_not_read: watched_not_read(pool, tenant, pid).await?,
        errors: errors(pool, tenant, pid, since).await?,
        model_used: false,
    })
}

async fn changed_sources(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    since: DateTime<Utc>,
    readable: Option<&[Uuid]>,
) -> Result<Vec<ChangedSource>, sqlx::Error> {
    let rows = sqlx::query(
        r#"
        SELECT s.id, s.provider, s.name, count(r.id) AS new_items, max(r.created_at) AS last_at
          FROM sources s
          JOIN source_revisions r
            ON r.tenant_id = s.tenant_id AND r.project_id = s.project_id AND r.source_id = s.id
         WHERE s.tenant_id = $1 AND s.project_id = $2 AND r.created_at > $3
           AND ($4::uuid[] IS NULL OR s.id = ANY($4))
         GROUP BY s.id, s.provider, s.name
         ORDER BY count(r.id) DESC, s.name
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(since)
    .bind(readable.map(|r| r.to_vec()))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| ChangedSource {
            source_id: r.get("id"),
            provider: r.get("provider"),
            name: r.get("name"),
            new_items: r.get("new_items"),
            last_item_at: r.get("last_at"),
        })
        .collect())
}

/// Statements first published in the period, and statements taken out of
/// memory in it (withdrawn, rejected after publication, or replaced).
/// Revoked ones are left out by the caller's delivery check.
async fn statements(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    since: DateTime<Utc>,
) -> Result<(Vec<BriefStatement>, Vec<BriefStatement>), sqlx::Error> {
    let text = "COALESCE(NULLIF(h.statement, ''), h.subject || ' ' || h.predicate || ' ' || h.object_value)";
    let added = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"
        SELECT h.claim_id, h.kind, {text} AS statement, h.known_at
          FROM claim_history h
         WHERE h.tenant_id = $1 AND h.project_id = $2
           AND h.review_status = 'approved' AND h.lifecycle = 'current'
           AND h.known_at > $3
           -- the first approved version: published in the period
           AND NOT EXISTS (SELECT 1 FROM claim_history e
                            WHERE e.tenant_id = h.tenant_id AND e.project_id = h.project_id
                              AND e.claim_id = h.claim_id AND e.claim_version < h.claim_version
                              AND e.review_status = 'approved')
           -- and still in memory
           AND h.claim_version = (SELECT max(x.claim_version) FROM claim_history x
                                   WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                                     AND x.claim_id = h.claim_id
                                     AND x.review_status = 'approved')
           AND NOT EXISTS (SELECT 1 FROM claim_history n
                            WHERE n.tenant_id = h.tenant_id AND n.project_id = h.project_id
                              AND n.claim_id = h.claim_id AND n.claim_version > h.claim_version)
         ORDER BY h.known_at DESC
         LIMIT 500
        "#
    )))
    .bind(tenant)
    .bind(project)
    .bind(since)
    .fetch_all(pool)
    .await?;
    let withdrawn = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"
        SELECT h.claim_id, h.kind, {text} AS statement, h.known_at,
               CASE WHEN h.lifecycle = 'superseded' THEN 'replaced' ELSE 'withdrawn' END AS how
          FROM claim_history h
         WHERE h.tenant_id = $1 AND h.project_id = $2 AND h.known_at > $3
           AND (h.support = 'withdrawn' OR h.review_status = 'rejected'
                OR h.lifecycle IN ('superseded', 'deprecated'))
           -- it had been in memory before
           AND EXISTS (SELECT 1 FROM claim_history e
                        WHERE e.tenant_id = h.tenant_id AND e.project_id = h.project_id
                          AND e.claim_id = h.claim_id AND e.claim_version < h.claim_version
                          AND e.review_status = 'approved' AND e.lifecycle = 'current')
           -- and is still out of it
           AND NOT EXISTS (SELECT 1 FROM claim_history n
                            WHERE n.tenant_id = h.tenant_id AND n.project_id = h.project_id
                              AND n.claim_id = h.claim_id AND n.claim_version > h.claim_version)
         ORDER BY h.known_at DESC
         LIMIT 500
        "#
    )))
    .bind(tenant)
    .bind(project)
    .bind(since)
    .fetch_all(pool)
    .await?;
    let row = |r: sqlx::postgres::PgRow, how: bool| BriefStatement {
        claim_id: r.get("claim_id"),
        statement: r.get("statement"),
        kind: r.get("kind"),
        at: r.get("known_at"),
        how: how.then(|| r.get("how")),
    };
    Ok((
        added.into_iter().map(|r| row(r, false)).collect(),
        withdrawn.into_iter().map(|r| row(r, true)).collect(),
    ))
}

/// Conflicts waiting for an answer — every one, whenever it was raised: a
/// conflict is a to-do, not news. Titles only, as the Review inbox lists them.
async fn open_conflicts(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT payload, created_at FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND status = 'open'
            AND payload IS NOT NULL AND submission_id IS NULL
          ORDER BY created_at",
    )
    .bind(tenant)
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let p: crate::review::ReviewProposal =
                serde_json::from_value(r.get::<Value, _>("payload")).ok()?;
            crate::review::is_conflict(&p).then(|| {
                json!({
                    "proposal_id": p.id,
                    "title": p.title,
                    "raised_at": r.get::<DateTime<Utc>, _>("created_at"),
                    "left_open": p.left_open_at.is_some(),
                })
            })
        })
        .take(LIST_LIMIT as usize)
        .collect())
}

/// Places the agent watches that it never read, or has not read for longer
/// than it meant to.
async fn watched_not_read(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query(
        r#"
        SELECT id, provider, label, url, last_checked_at, check_every_days
          FROM agent_sources
         WHERE tenant_id = $1 AND project_id = $2 AND status = 'watching'
           AND (last_checked_at IS NULL
                OR last_checked_at < NOW() - make_interval(days => check_every_days))
         ORDER BY last_checked_at NULLS FIRST, label
         LIMIT $3
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(LIST_LIMIT)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let last: Option<DateTime<Utc>> = r.get("last_checked_at");
            json!({
                "id": r.get::<Uuid, _>("id"),
                "provider": r.get::<String, _>("provider"),
                "label": r.get::<String, _>("label"),
                "url": r.get::<String, _>("url"),
                "last_read_at": last,
                "check_every_days": r.get::<i32, _>("check_every_days"),
                "state": if last.is_none() { "never_read" } else { "overdue" },
            })
        })
        .collect())
}

/// Why a run started, in words (as the Agents page says it).
fn trigger_words(trigger: &str) -> &str {
    match trigger {
        "schedule" => "scheduled",
        "manual" => "started by hand",
        "continue" => "continuing the last run",
        "rebuild" => "memory rebuild",
        "faq" => "frequent questions",
        "verify" => "checking conflicts",
        other => other,
    }
}

/// What failed in the period: agent runs, agent steps recorded as
/// checkpoints, and sources that stopped — each with the Activity fix.
async fn errors(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    since: DateTime<Utc>,
) -> Result<Vec<BriefFailure>, sqlx::Error> {
    let mut out = Vec::new();
    let runs = sqlx::query(
        "SELECT trigger, COALESCE(error, summary) AS error, COALESCE(finished_at, started_at) AS at,
                started_at
           FROM agent_runs
          WHERE tenant_id = $1 AND project_id = $2 AND status = 'failed'
            AND COALESCE(finished_at, started_at) > $3
          ORDER BY at DESC LIMIT $4",
    )
    .bind(tenant)
    .bind(project)
    .bind(since)
    .bind(LIST_LIMIT)
    .fetch_all(pool)
    .await?;
    for r in runs {
        let error: String = r.get("error");
        let trigger: String = r.get("trigger");
        let at: DateTime<Utc> = r.get("at");
        let started: DateTime<Utc> = r.get("started_at");
        // Why it ran, in words; and when it began, when that was long before
        // it was closed (a run cut off by a restart is closed at the next
        // start).
        let mut what = format!("Agent run ({})", trigger_words(&trigger));
        if at - started > chrono::Duration::hours(12) {
            what = format!(
                "Agent run ({}, started {})",
                trigger_words(&trigger),
                started.format("%Y-%m-%d")
            );
        }
        out.push(BriefFailure {
            what,
            at: r.get("at"),
            explained: explain(&error),
            error,
        });
    }
    let steps = sqlx::query(
        "SELECT c.agent, c.last_status, COALESCE(c.last_finished_at, c.last_started_at) AS at,
                s.name
           FROM agent_checkpoints c
           LEFT JOIN sources s ON s.tenant_id = c.tenant_id AND s.project_id = c.project_id
                              AND s.id::text = c.scope
          WHERE c.tenant_id = $1 AND c.project_id = $2 AND c.last_status LIKE 'failed%'
            AND COALESCE(c.last_finished_at, c.last_started_at) > $3
            AND c.agent <> 'agent'
          ORDER BY at DESC LIMIT $4",
    )
    .bind(tenant)
    .bind(project)
    .bind(since)
    .bind(LIST_LIMIT)
    .fetch_all(pool)
    .await?;
    for r in steps {
        let error: String = r.get("last_status");
        let agent: String = r.get("agent");
        let name: Option<String> = r.get("name");
        out.push(BriefFailure {
            what: match name {
                Some(n) => format!("{agent} · {n}"),
                None => agent,
            },
            at: r.get("at"),
            explained: explain(&error),
            error,
        });
    }
    let jobs = sqlx::query(
        "SELECT s.name, j.last_error, j.updated_at
           FROM collection_jobs j
           JOIN sources s ON s.tenant_id = j.tenant_id AND s.project_id = j.project_id
                         AND s.id = j.source_id
          WHERE j.tenant_id = $1 AND j.project_id = $2 AND j.state = 'dead'
            AND j.last_error IS NOT NULL AND j.updated_at > $3
          ORDER BY j.updated_at DESC LIMIT $4",
    )
    .bind(tenant)
    .bind(project)
    .bind(since)
    .bind(LIST_LIMIT)
    .fetch_all(pool)
    .await?;
    for r in jobs {
        let error: String = r.get("last_error");
        out.push(BriefFailure {
            what: format!("Source · {}", r.get::<String, _>("name")),
            at: r.get("updated_at"),
            explained: explain(&error),
            error,
        });
    }
    out.sort_by_key(|e| std::cmp::Reverse(e.at));
    Ok(out)
}

#[derive(Debug, Deserialize)]
pub struct BriefQuery {
    /// The last N hours instead of "since my last brief".
    #[serde(default)]
    pub hours: Option<i64>,
}

fn unavailable() -> ApiError {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "ledger_unavailable"})),
    )
}

fn failed(e: impl std::fmt::Display) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "brief_failed", "detail": e.to_string()})),
    )
}

async fn guard(state: &AppState, caller: &Caller, id: Uuid) -> Result<PgPool, ApiError> {
    let project = ProjectId::from_uuid(id);
    state
        .authorize(
            caller,
            Some(project),
            korestra_domain::authz::Action::ReadContent,
        )
        .await?;
    let pool = state.pg.clone().ok_or_else(unavailable)?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM projects WHERE tenant_id = $1 AND id = $2)",
    )
    .bind(caller.context.tenant_id.as_uuid())
    .bind(id)
    .fetch_one(&pool)
    .await
    .map_err(failed)?;
    if !exists {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "project_not_found"})),
        ));
    }
    Ok(pool)
}

/// `GET /api/v1/projects/{id}/brief[?hours=N]`
pub async fn get_brief(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Query(query): Query<BriefQuery>,
) -> Result<Json<Brief>, ApiError> {
    let pool = guard(&state, &caller, id).await?;
    let project = ProjectId::from_uuid(id);
    let scope = state.source_scope(&caller, project).await?;
    let brief = build(&pool, caller.context, project, scope, query.hours)
        .await
        .map_err(failed)?;
    Ok(Json(brief))
}

#[derive(Debug, Deserialize)]
pub struct SeenBody {
    /// The `generated_at` of the brief that was read; now when absent.
    #[serde(default)]
    pub at: Option<DateTime<Utc>>,
}

/// `POST /api/v1/projects/{id}/brief/seen` `{"at"}` — the next brief starts
/// there.
pub async fn post_seen(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(body): Json<SeenBody>,
) -> Result<Json<Value>, ApiError> {
    let pool = guard(&state, &caller, id).await?;
    let at = mark_seen(
        &pool,
        caller.context,
        ProjectId::from_uuid(id),
        body.at.unwrap_or_else(Utc::now),
    )
    .await
    .map_err(failed)?;
    Ok(Json(json!({ "seen_at": at })))
}
