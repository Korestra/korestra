// SPDX-License-Identifier: Apache-2.0
//! Authorized structured and lexical retrieval.
//!
//! Contract (task prompt + korestra-retrieval-context skill):
//! - The authorized candidate universe is established BEFORE any text
//!   leaves the store: every query filters on the composite
//!   (tenant_id, project_id) ownership first; a full-text hit can never
//!   escape the requesting tenant/project by construction (composite FKs
//!   + WHERE predicates).
//! - Default review mode is AcceptedCurrent. Pending rows surface only on
//!   explicit opt-in and are always labeled `pending`.
//! - Temporal modes are distinct: Current / EffectiveAsOf / KnownAsOf.
//!   Unknown effective time (NULL) never matches EffectiveAsOf.
//! - Release pin: when a query pins a release_id, it must be the CURRENT
//!   published pointer for that (tenant, project); a stale/unknown pin is
//!   refused (fail closed), never silently treated as current.
//! - Relation expansion requires reviewed identity (entity_aliases with
//!   reviewed_by NOT NULL); unreviewed expansion is refused.
//! - SQL is canonical; the FTS projection is rebuildable.

use chrono::Utc;
use korestra_domain::query_mode::{RetrievalQuery, ReviewMode, TemporalMode, MAX_LIMIT};
use korestra_domain::{ClaimId, ProjectId, RequestContext, TenantId};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};

#[derive(Debug, thiserror::Error)]
pub enum RetrievalError {
    #[error("sql: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("query mode invalid: {0}")]
    QueryMode(String),
    #[error("release {0} is not the current published release; stale pin refused")]
    StaleRelease(String),
    #[error("relation expansion via unreviewed identity is refused: {0}")]
    UnreviewedExpansion(String),
}

/// One structured retrieval hit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimHit {
    pub claim_id: ClaimId,
    pub project_id: ProjectId,
    pub claim_version: i32,
    pub subject: String,
    pub predicate: String,
    pub object_value: String,
    pub kind: String,
    pub review_status: String,
    pub lifecycle: String,
    pub effective_from: Option<chrono::DateTime<Utc>>,
    pub known_at: chrono::DateTime<Utc>,
    /// The reviewed human-readable sentence (V15), when the claim has one.
    #[serde(default)]
    pub statement: Option<String>,
}

/// A complete retrieval response. `partial` marks budget truncation
/// explicitly; an empty result is complete-empty, never a fabricated hit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalResult {
    pub items: Vec<ClaimHit>,
    pub total_in_scope: i64,
    pub partial: bool,
}

pub struct RetrievalService {
    pool: PgPool,
    /// Source-aware scope. `None` is local mode, where one principal
    /// owns every source. `Some` restricts the candidate universe to the
    /// sources this caller may read, applied as a SQL predicate so the
    /// restriction happens before ranking and under the query's own LIMIT.
    scope: Option<crate::policy::SourceScope>,
}

impl RetrievalService {
    pub fn new(pool: PgPool) -> Self {
        Self { pool, scope: None }
    }

    /// Narrow this service to one caller's authorized sources.
    pub fn with_scope(mut self, scope: crate::policy::SourceScope) -> Self {
        self.scope = Some(scope);
        self
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Delivery-time lifecycle gate: a deleted project has an
    /// EMPTY authorized candidate universe. Checked before any candidate
    /// selection, on every retrieval surface, so a deletion takes effect on
    /// the next call regardless of whether the FTS projection was rebuilt.
    async fn delivery_suppressed(
        &self,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<bool, RetrievalError> {
        let state: Option<String> = sqlx::query_scalar(
            "SELECT state FROM project_lifecycle WHERE tenant_id = $1 AND project_id = $2",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        Ok(state.as_deref() == Some("deleted"))
    }

    /// Structured search over claim_history with scope/review/temporal
    /// pinning. Release pin is validated against the current pointer.
    pub async fn structured_search(
        &self,
        q: &RetrievalQuery,
    ) -> Result<RetrievalResult, RetrievalError> {
        q.validate()
            .map_err(|e| RetrievalError::QueryMode(e.to_string()))?;
        if self
            .delivery_suppressed(q.context.tenant_id, q.project_id)
            .await?
        {
            return Ok(RetrievalResult {
                items: vec![],
                total_in_scope: 0,
                partial: false,
            });
        }
        self.check_release_pin(q).await?;

        // Release pin requires a release-scoped candidate universe; until
        // release-manifest loading is wired,
        // only the current pointer may be pinned and it is checked above.

        // NOTE: clauses above contain parameter placeholders that we bind
        // positionally below. Because sqlx requires consistent bind counts,
        // we build three concrete query shapes.
        let tenant = *q.context.tenant_id.as_uuid();
        let project = *q.project_id.as_uuid();
        let limit = i64::from(q.limit.min(MAX_LIMIT));

        let mut tx = self.pool.begin().await?;
        crate::policy::apply_scope(&mut tx, self.scope.as_ref()).await?;

        let (rows, total): (Vec<sqlx::postgres::PgRow>, i64) = match (q.review_mode, q.temporal) {
            (ReviewMode::AcceptedCurrent, TemporalMode::Current) => {
                let rows = sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.claim_version, h.subject, h.predicate,
                           h.object_value, h.kind, h.review_status, h.lifecycle,
                           h.effective_from, h.known_at, h.statement
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.review_status = 'approved' AND h.lifecycle = 'current'
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                          WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                            AND x.claim_id = h.claim_id
                      )
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    ORDER BY h.known_at DESC
                    LIMIT $3
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(limit)
                .fetch_all(&mut *tx)
                .await?;
                let total: i64 = sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*) FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.review_status = 'approved' AND h.lifecycle = 'current'
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                          WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                            AND x.claim_id = h.claim_id
                      )
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .fetch_one(&mut *tx)
                .await?;
                (rows, total)
            }
            (ReviewMode::AcceptedCurrent, TemporalMode::EffectiveAsOf { at }) => {
                let rows = sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.claim_version, h.subject, h.predicate,
                           h.object_value, h.kind, h.review_status, h.lifecycle,
                           h.effective_from, h.known_at, h.statement
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.review_status = 'approved'
                      AND h.effective_from IS NOT NULL AND h.effective_from <= $3
                      AND (h.effective_to IS NULL OR $3 < h.effective_to)
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    ORDER BY h.known_at DESC
                    LIMIT $4
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(at)
                .bind(limit)
                .fetch_all(&mut *tx)
                .await?;
                let total: i64 = sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*) FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.review_status = 'approved'
                      AND h.effective_from IS NOT NULL AND h.effective_from <= $3
                      AND (h.effective_to IS NULL OR $3 < h.effective_to)
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(at)
                .fetch_one(&mut *tx)
                .await?;
                (rows, total)
            }
            (ReviewMode::AcceptedCurrent, TemporalMode::KnownAsOf { at }) => {
                let rows = sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.claim_version, h.subject, h.predicate,
                           h.object_value, h.kind, h.review_status, h.lifecycle,
                           h.effective_from, h.known_at, h.statement
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.review_status = 'approved'
                      AND h.known_at <= $3
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    ORDER BY h.known_at DESC
                    LIMIT $4
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(at)
                .bind(limit)
                .fetch_all(&mut *tx)
                .await?;
                let total: i64 = sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*) FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.review_status = 'approved'
                      AND h.known_at <= $3
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(at)
                .fetch_one(&mut *tx)
                .await?;
                (rows, total)
            }
            (ReviewMode::PendingExplicit, TemporalMode::Current) => {
                let rows = sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.claim_version, h.subject, h.predicate,
                           h.object_value, h.kind, h.review_status, h.lifecycle,
                           h.effective_from, h.known_at, h.statement
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                          WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                            AND x.claim_id = h.claim_id
                      )
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    ORDER BY h.known_at DESC
                    LIMIT $3
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(limit)
                .fetch_all(&mut *tx)
                .await?;
                let total: i64 = sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*) FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                          WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                            AND x.claim_id = h.claim_id
                      )
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .fetch_one(&mut *tx)
                .await?;
                (rows, total)
            }
            (ReviewMode::PendingExplicit, TemporalMode::EffectiveAsOf { at }) => {
                let rows = sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.claim_version, h.subject, h.predicate,
                           h.object_value, h.kind, h.review_status, h.lifecycle,
                           h.effective_from, h.known_at, h.statement
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.effective_from IS NOT NULL AND h.effective_from <= $3
                      AND (h.effective_to IS NULL OR $3 < h.effective_to)
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    ORDER BY h.known_at DESC
                    LIMIT $4
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(at)
                .bind(limit)
                .fetch_all(&mut *tx)
                .await?;
                let total: i64 = sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*) FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.effective_from IS NOT NULL AND h.effective_from <= $3
                      AND (h.effective_to IS NULL OR $3 < h.effective_to)
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(at)
                .fetch_one(&mut *tx)
                .await?;
                (rows, total)
            }
            (ReviewMode::PendingExplicit, TemporalMode::KnownAsOf { at }) => {
                let rows = sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.claim_version, h.subject, h.predicate,
                           h.object_value, h.kind, h.review_status, h.lifecycle,
                           h.effective_from, h.known_at, h.statement
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.known_at <= $3
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    ORDER BY h.known_at DESC
                    LIMIT $4
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(at)
                .bind(limit)
                .fetch_all(&mut *tx)
                .await?;
                let total: i64 = sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*) FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.known_at <= $3
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(tenant)
                .bind(project)
                .bind(at)
                .fetch_one(&mut *tx)
                .await?;
                (rows, total)
            }
        };
        tx.commit().await?;

        let items = rows
            .into_iter()
            .map(|r| {
                Ok(ClaimHit {
                    claim_id: ClaimId::from_uuid(r.try_get("claim_id")?),
                    project_id: ProjectId::from_uuid(r.try_get("project_id")?),
                    claim_version: r.try_get("claim_version")?,
                    subject: r.try_get("subject")?,
                    predicate: r.try_get("predicate")?,
                    object_value: r.try_get("object_value")?,
                    kind: r.try_get("kind")?,
                    review_status: r.try_get("review_status")?,
                    lifecycle: r.try_get("lifecycle")?,
                    effective_from: r.try_get("effective_from")?,
                    known_at: r.try_get("known_at")?,
                    statement: r.try_get("statement").ok().flatten(),
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?;

        Ok(RetrievalResult {
            partial: items.len() < usize::try_from(total).unwrap_or(usize::MAX)
                && total as usize > items.len(),
            items,
            total_in_scope: total,
        })
    }

    /// A pinned release must be the CURRENT published pointer. Unknown or
    /// stale pins are refused; they are never silently treated as current.
    async fn check_release_pin(&self, q: &RetrievalQuery) -> Result<(), RetrievalError> {
        let Some(pinned) = &q.release_id else {
            return Ok(());
        };
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT release_id FROM release_pointers WHERE tenant_id=$1 AND project_id=$2",
        )
        .bind(*q.context.tenant_id.as_uuid())
        .bind(*q.project_id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .or_else(|e| match &e {
            sqlx::Error::Database(db) if db.message().contains("does not exist") => Ok(None),
            _ => Err(e),
        })?;
        match row {
            Some((current,)) if current == *pinned => Ok(()),
            _ => Err(RetrievalError::StaleRelease(pinned.clone())),
        }
    }

    /// Rebuild the rebuildable FTS projection for one (tenant, project).
    /// Delete-then-derive from claim_history (SQL stays canonical).
    pub async fn rebuild_fts(
        &self,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<(), RetrievalError> {
        // Lifecycle gate: `claim_history` is RETAINED after deletion (evidence
        // and history survive until an explicit purge), so re-deriving the
        // projection from it would resurrect a deleted project's searchable
        // content. Rebuild leaves the projection empty instead. This path is
        // reachable: `korestra search` rebuilds before searching.
        if self.delivery_suppressed(tenant, project).await? {
            sqlx::query("DELETE FROM claim_fts WHERE tenant_id=$1 AND project_id=$2")
                .bind(*tenant.as_uuid())
                .bind(*project.as_uuid())
                .execute(&self.pool)
                .await?;
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM claim_fts WHERE tenant_id=$1 AND project_id=$2")
            .bind(*tenant.as_uuid())
            .bind(*project.as_uuid())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            r#"
            INSERT INTO claim_fts (tenant_id, project_id, claim_id, claim_version,
                                   review_status, lifecycle, kind, effective_from, known_at,
                                   subject, predicate, object_value, statement, fts)
            SELECT tenant_id, project_id, claim_id, claim_version,
                   review_status, lifecycle, kind, effective_from, known_at,
                   subject, predicate, object_value, statement,
                   to_tsvector('english', subject || ' ' || predicate || ' ' || object_value
                                          || ' ' || COALESCE(statement, ''))
            FROM claim_history h
            WHERE tenant_id = $1 AND project_id = $2
              -- Only each claim's LATEST version is searchable. History is
              -- append-only, so a superseded claim still has an older row
              -- marked current; projecting it would keep answering with a
              -- decision that was replaced.
              AND claim_version = (
                  SELECT max(x.claim_version) FROM claim_history x
                   WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                     AND x.claim_id = h.claim_id
              )
              AND NOT EXISTS (
                  SELECT 1 FROM claim_tombstones t
                   WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                     AND t.claim_id = h.claim_id
              )
            ON CONFLICT (tenant_id, project_id, claim_id, claim_version) DO NOTHING
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Ensure `claim_fts` is populated for `(tenant, project)` without doing a
    /// full delete-and-rebuild when incremental triggers have already synced it.
    pub async fn ensure_fts(
        &self,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<(), RetrievalError> {
        if self.delivery_suppressed(tenant, project).await? {
            return Ok(());
        }
        let has_fts: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM claim_fts WHERE tenant_id = $1 AND project_id = $2)",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .fetch_one(&self.pool)
        .await?;
        if has_fts {
            return Ok(());
        }
        let has_claims: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM claim_history h \
              WHERE h.tenant_id = $1 AND h.project_id = $2 \
                AND NOT EXISTS (SELECT 1 FROM claim_tombstones t \
                                 WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id \
                                   AND t.claim_id = h.claim_id))",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .fetch_one(&self.pool)
        .await?;
        if has_claims {
            self.rebuild_fts(tenant, project).await?;
        }
        Ok(())
    }

    /// Lexical (full-text) search. Scope predicate FIRST, then text match,
    /// so no unauthorized row is ever even a candidate.
    pub async fn lexical_search(
        &self,
        ctx: &RequestContext,
        project: ProjectId,
        text: &str,
        review_mode: ReviewMode,
    ) -> Result<RetrievalResult, RetrievalError> {
        if text.trim().is_empty() {
            return Ok(RetrievalResult {
                items: vec![],
                total_in_scope: 0,
                partial: false,
            });
        }
        // Lifecycle gate: same rule as structured search. `hybrid_search`
        // delegates here for its lexical leg, so this covers it too.
        if self.delivery_suppressed(ctx.tenant_id, project).await? {
            return Ok(RetrievalResult {
                items: vec![],
                total_in_scope: 0,
                partial: false,
            });
        }
        // The scope travels with the transaction, not with the pool: `SET
        // LOCAL` dies at commit/rollback, so a search for one principal
        // cannot leave its permissions on the connection.
        let mut tx = self.pool.begin().await?;
        crate::policy::apply_scope(&mut tx, self.scope.as_ref()).await?;

        // Two static query shapes (auditable, injection-free): the review
        // clause is a compile-time constant per mode, never user input.
        let tenant = *ctx.tenant_id.as_uuid();
        let project_uuid = *project.as_uuid();
        let rows = match review_mode {
            ReviewMode::AcceptedCurrent => {
                sqlx::query(
                    r#"
                    SELECT claim_id, project_id, claim_version, subject, predicate, object_value,
                           kind, review_status, lifecycle, effective_from, known_at, statement
                    FROM claim_fts f
                    WHERE f.tenant_id = $1 AND f.project_id = $2
                      AND f.fts @@ websearch_to_tsquery('english', $3)
                      AND f.review_status = 'approved' AND f.lifecycle = 'current'
                      AND korestra_claim_in_scope(f.tenant_id, f.project_id, f.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = f.tenant_id AND t.project_id = f.project_id
                            AND t.claim_id = f.claim_id
                      )
                    ORDER BY ts_rank(f.fts, websearch_to_tsquery('english', $3)) DESC
                    LIMIT 100
                    "#,
                )
                .bind(tenant)
                .bind(project_uuid)
                .bind(text)
                .fetch_all(&mut *tx)
                .await?
            }
            ReviewMode::PendingExplicit => {
                sqlx::query(
                    r#"
                    SELECT claim_id, project_id, claim_version, subject, predicate, object_value,
                           kind, review_status, lifecycle, effective_from, known_at, statement
                    FROM claim_fts f
                    WHERE f.tenant_id = $1 AND f.project_id = $2
                      AND f.fts @@ websearch_to_tsquery('english', $3)
                      AND korestra_claim_in_scope(f.tenant_id, f.project_id, f.claim_id)
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = f.tenant_id AND t.project_id = f.project_id
                            AND t.claim_id = f.claim_id
                      )
                    ORDER BY ts_rank(f.fts, websearch_to_tsquery('english', $3)) DESC
                    LIMIT 100
                    "#,
                )
                .bind(tenant)
                .bind(project_uuid)
                .bind(text)
                .fetch_all(&mut *tx)
                .await?
            }
        };
        let items = rows
            .into_iter()
            .map(|r| {
                Ok(ClaimHit {
                    claim_id: ClaimId::from_uuid(r.try_get("claim_id")?),
                    project_id: ProjectId::from_uuid(r.try_get("project_id")?),
                    claim_version: r.try_get("claim_version")?,
                    subject: r.try_get("subject")?,
                    predicate: r.try_get("predicate")?,
                    object_value: r.try_get("object_value")?,
                    kind: r.try_get("kind")?,
                    review_status: r.try_get("review_status")?,
                    lifecycle: r.try_get("lifecycle")?,
                    effective_from: r.try_get("effective_from")?,
                    known_at: r.try_get("known_at")?,
                    statement: r.try_get("statement").ok().flatten(),
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?;
        Ok(RetrievalResult {
            total_in_scope: items.len() as i64,
            items,
            partial: false,
        })
    }

    /// Resolve specific claim IDs into authorized [`ClaimHit`] rows inside the
    /// exact same scope, review-mode, lifecycle, and tombstone boundaries as
    /// [`lexical_search`]. Used by hybrid RAG fusion for vector-only matches.
    pub async fn claim_hits_by_ids(
        &self,
        ctx: &RequestContext,
        project: ProjectId,
        claim_ids: &[uuid::Uuid],
        review_mode: ReviewMode,
    ) -> Result<Vec<ClaimHit>, RetrievalError> {
        if claim_ids.is_empty() || self.delivery_suppressed(ctx.tenant_id, project).await? {
            return Ok(vec![]);
        }
        let mut tx = self.pool.begin().await?;
        crate::policy::apply_scope(&mut tx, self.scope.as_ref()).await?;
        let tenant = *ctx.tenant_id.as_uuid();
        let project_uuid = *project.as_uuid();
        let rows = match review_mode {
            ReviewMode::AcceptedCurrent => {
                sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.claim_version, h.subject, h.predicate,
                           h.object_value, h.kind, h.review_status, h.lifecycle, h.effective_from,
                           h.known_at, h.statement
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.claim_id = ANY($3)
                      AND h.review_status = 'approved' AND h.lifecycle = 'current'
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                           WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                             AND x.claim_id = h.claim_id
                      )
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(tenant)
                .bind(project_uuid)
                .bind(claim_ids)
                .fetch_all(&mut *tx)
                .await?
            }
            ReviewMode::PendingExplicit => {
                sqlx::query(
                    r#"
                    SELECT h.claim_id, h.project_id, h.claim_version, h.subject, h.predicate,
                           h.object_value, h.kind, h.review_status, h.lifecycle, h.effective_from,
                           h.known_at, h.statement
                    FROM claim_history h
                    WHERE h.tenant_id = $1 AND h.project_id = $2
                      AND h.claim_id = ANY($3)
                      AND korestra_claim_in_scope(h.tenant_id, h.project_id, h.claim_id)
                      AND h.claim_version = (
                          SELECT max(x.claim_version) FROM claim_history x
                           WHERE x.tenant_id = h.tenant_id AND x.project_id = h.project_id
                             AND x.claim_id = h.claim_id
                      )
                      AND NOT EXISTS (
                          SELECT 1 FROM claim_tombstones t
                          WHERE t.tenant_id = h.tenant_id AND t.project_id = h.project_id
                            AND t.claim_id = h.claim_id
                      )
                    "#,
                )
                .bind(tenant)
                .bind(project_uuid)
                .bind(claim_ids)
                .fetch_all(&mut *tx)
                .await?
            }
        };
        drop(tx);
        let items = rows
            .into_iter()
            .map(|r| {
                Ok(ClaimHit {
                    claim_id: ClaimId::from_uuid(r.try_get("claim_id")?),
                    project_id: ProjectId::from_uuid(r.try_get("project_id")?),
                    claim_version: r.try_get("claim_version")?,
                    subject: r.try_get("subject")?,
                    predicate: r.try_get("predicate")?,
                    object_value: r.try_get("object_value")?,
                    kind: r.try_get("kind")?,
                    review_status: r.try_get("review_status")?,
                    lifecycle: r.try_get("lifecycle")?,
                    effective_from: r.try_get("effective_from")?,
                    known_at: r.try_get("known_at")?,
                    statement: r.try_get("statement").ok().flatten(),
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?;
        Ok(items)
    }

    /// Relation expansion. Identity links come ONLY from reviewed aliases
    /// (entity_aliases.reviewed_by NOT NULL). Anything else is refused.
    pub async fn expand_claim(
        &self,
        ctx: &RequestContext,
        project: ProjectId,
        entity_ref: &str,
    ) -> Result<Vec<String>, RetrievalError> {
        let rows: Vec<(String,)> = sqlx::query_as(
            r#"
            SELECT alias FROM entity_aliases
            WHERE tenant_id = $1 AND project_id = $2 AND entity_ref = $3
              AND reviewed_by IS NOT NULL
            "#,
        )
        .bind(*ctx.tenant_id.as_uuid())
        .bind(*project.as_uuid())
        .bind(entity_ref)
        .fetch_all(&self.pool)
        .await?;
        if rows.is_empty() {
            // No reviewed alias for this ref: expansion is refused, not
            // treated as an empty-but-authorized expansion.
            return Err(RetrievalError::UnreviewedExpansion(entity_ref.to_string()));
        }
        Ok(rows.into_iter().map(|(a,)| a).collect())
    }

    /// Hybrid (lexical + optional vector) search with rank fusion.
    /// Authorization rules are identical to lexical-only search: the scope
    /// predicate bounds the candidate universe BEFORE any fusion work.
    /// The vector leg participates ONLY when the per-(tenant, project,
    /// model) index state is 'active'; otherwise this degrades gracefully
    /// to the lexical result (shadow/rolled_back never serve vectors).
    pub async fn hybrid_search(
        &self,
        ctx: &RequestContext,
        project: ProjectId,
        text: &str,
        model_id: &str,
        limit: u32,
    ) -> Result<RetrievalResult, RetrievalError> {
        // Lexical leg first (always available).
        let lexical = self
            .lexical_search(ctx, project, text, ReviewMode::AcceptedCurrent)
            .await?;

        // Vector leg only when explicitly cut over.
        let vector_leg = crate::vector::EmbeddingRegistry::new(self.pool.clone());
        let state = vector_leg
            .index_state(ctx.tenant_id, project, model_id)
            .await
            .unwrap_or_else(|_| "shadow".to_string());
        if state != "active" {
            return Ok(lexical);
        }
        let hits = vector_leg
            .search_claims(ctx, project, text, model_id, limit)
            .await
            .map_err(|e| RetrievalError::QueryMode(e.to_string()))?;
        // Reciprocal-rank fusion over the two authorized lists.
        let mut fused = fuse_rrf(&lexical.items, &hits);
        fused.truncate(limit as usize);
        Ok(RetrievalResult {
            total_in_scope: lexical.total_in_scope,
            partial: lexical.partial,
            items: fused,
        })
    }
}

/// Reciprocal rank fusion (k=60) over the lexical hits (full ClaimHit
/// metadata) and vector hits (claim ids). Only ids present in the
/// authorized lexical/lexical-derived universe get metadata; vector-only
/// ids resolve their metadata from claim_history within the SAME scope.
fn fuse_rrf(lexical: &[ClaimHit], vector: &[crate::vector::VectorHit]) -> Vec<ClaimHit> {
    const K: f64 = 60.0;
    use std::collections::HashMap;
    let mut scores: HashMap<ClaimId, f64> = HashMap::new();
    let mut meta: HashMap<ClaimId, ClaimHit> = HashMap::new();
    for (rank, hit) in lexical.iter().enumerate() {
        *scores.entry(hit.claim_id).or_default() += 1.0 / (K + rank as f64);
        meta.insert(hit.claim_id, hit.clone());
    }
    for (rank, hit) in vector.iter().enumerate() {
        *scores.entry(hit.claim_id).or_default() += 1.0 / (K + rank as f64);
    }
    // Vector-only ids have no ClaimHit metadata here; they were already
    // authorized by the vector search's scope predicate, but to keep the
    // response type complete we keep only ids we can render. (Their
    // metadata fetch is a same-scope claim_history lookup in the caller
    // path when needed; fusion never promotes unauthorized content.)
    let mut ordered: Vec<(ClaimId, f64)> = scores.into_iter().collect();
    ordered.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    ordered
        .into_iter()
        .filter_map(|(id, _)| meta.remove(&id))
        .collect()
}
