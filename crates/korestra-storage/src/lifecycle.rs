// SPDX-License-Identifier: Apache-2.0
//! Project lifecycle (archive / unarchive / delete).
//!
//! Why this is a service and not a settings field: `projects.archived` (V1)
//! is a registry preference. "Archive stops jobs" is an OPERATIONAL
//! guarantee, so archiving has to reach the scheduler and the job claim
//! path, and deletion has to reach every delivery surface. Both are
//! decided here against the canonical `project_lifecycle` table.
//!
//! Contract:
//! - `active -> archived` is reversible. `-> deleted` is TERMINAL: a deleted
//!   project can never be unarchived, because that would resurrect content
//!   the owner asked to remove.
//! - Archiving disables the project's source schedules (reusing the existing
//!   `collection_schedules.enabled` flag rather than inventing a parallel
//!   switch) AND records the state that `PgJobStore::claim_next` consults.
//!   Both happen in ONE transaction, so a crash cannot leave a project
//!   archived-but-still-collecting.
//! - An in-flight job is NOT killed mid-run: the existing fencing/lease
//!   contract already prevents a stale worker from completing after its
//!   lease lapses, and the claim guard prevents it being picked up again.
//!   Cutting a running job's transaction would risk a cursor advance
//!   without evidence, which the V4 CHECK constraint forbids anyway.
//! - Deletion drops REBUILDABLE projections (FTS) and records a lifecycle
//!   tombstone that suppresses delivery immediately. Exact evidence and
//!   history rows are retained until an explicit purge — suppression must
//!   not wait for, or depend on, byte destruction.

use chrono::{DateTime, Utc};
use korestra_domain::{ProjectId, TenantId};
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleState {
    Active,
    Archived,
    Deleted,
}

impl LifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            LifecycleState::Active => "active",
            LifecycleState::Archived => "archived",
            LifecycleState::Deleted => "deleted",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(LifecycleState::Active),
            "archived" => Some(LifecycleState::Archived),
            "deleted" => Some(LifecycleState::Deleted),
            _ => None,
        }
    }

    /// Whether content in this state may be DELIVERED (answers, citations,
    /// exports, MCP reads). Archived projects stay readable — archiving
    /// stops collection, it does not hide history. Deleted does not.
    pub fn allows_delivery(self) -> bool {
        matches!(self, LifecycleState::Active | LifecycleState::Archived)
    }

    /// Whether background collection may run for this project.
    pub fn allows_collection(self) -> bool {
        matches!(self, LifecycleState::Active)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LifecycleError {
    #[error("sql: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("project not found")]
    NotFound,
    #[error("project is deleted; this transition is terminal and cannot be reversed")]
    Deleted,
    #[error("unknown lifecycle state stored: {0}")]
    UnknownState(String),
}

/// What a deletion actually invalidated. Returned so the caller (and the
/// UI) can report the real consequence instead of a bare "ok".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeletionReport {
    pub schedules_disabled: u64,
    pub jobs_cancelled: u64,
    /// Rebuildable retrieval projection rows dropped (claim + evidence FTS).
    pub projections_dropped: u64,
    /// Claims suppressed from delivery by a tombstone.
    pub claims_tombstoned: u64,
}

pub struct ProjectLifecycleService {
    pool: PgPool,
}

impl ProjectLifecycleService {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Every project's lifecycle state for one tenant, in one query.
    ///
    /// Read paths (the registry listing, the project detail pane) need this
    /// for EVERY project they show; asking `state` per project would be a
    /// query per row. Projects with no lifecycle row are ACTIVE, exactly as
    /// `state` decides it, and are returned so a caller never has to guess
    /// between "active" and "not loaded".
    pub async fn states(
        &self,
        tenant: TenantId,
    ) -> Result<std::collections::HashMap<Uuid, LifecycleState>, LifecycleError> {
        let rows = sqlx::query(
            r#"
            SELECT p.id AS id, l.state AS state
              FROM projects p
              LEFT JOIN project_lifecycle l
                     ON l.tenant_id = p.tenant_id AND l.project_id = p.id
             WHERE p.tenant_id = $1
            "#,
        )
        .bind(*tenant.as_uuid())
        .fetch_all(&self.pool)
        .await?;

        let mut out = std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            let id: Uuid = row.try_get("id")?;
            let state: Option<String> = row.try_get("state")?;
            let parsed = match state {
                None => LifecycleState::Active,
                Some(s) => LifecycleState::parse(&s).ok_or(LifecycleError::UnknownState(s))?,
            };
            out.insert(id, parsed);
        }
        Ok(out)
    }

    /// Current lifecycle state. A project with no lifecycle row is ACTIVE
    /// (fail-open for collection is correct here: the absence of a row means
    /// nobody ever archived it). A project that does not exist at all is
    /// `NotFound` — never silently "active".
    pub async fn state(
        &self,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<LifecycleState, LifecycleError> {
        let row = sqlx::query(
            r#"
            SELECT l.state AS state
              FROM projects p
              LEFT JOIN project_lifecycle l
                     ON l.tenant_id = p.tenant_id AND l.project_id = p.id
             WHERE p.tenant_id = $1 AND p.id = $2
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Err(LifecycleError::NotFound);
        };
        let state: Option<String> = row.try_get("state")?;
        match state {
            None => Ok(LifecycleState::Active),
            Some(s) => LifecycleState::parse(&s).ok_or(LifecycleError::UnknownState(s)),
        }
    }

    /// Archive: stop future collection and make queued/stale work
    /// unclaimable, atomically. Idempotent — archiving twice is a no-op.
    pub async fn archive(
        &self,
        tenant: TenantId,
        project: ProjectId,
        actor: &str,
        reason: &str,
    ) -> Result<LifecycleState, LifecycleError> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let from = Self::lock_state(&mut tx, tenant, project).await?;
        if from == LifecycleState::Deleted {
            tx.rollback().await.ok();
            return Err(LifecycleError::Deleted);
        }
        Self::write_state(
            &mut tx,
            tenant,
            project,
            LifecycleState::Archived,
            actor,
            reason,
            now,
        )
        .await?;
        // Keep the V1 registry flag in sync so existing list/manifest reads
        // agree with the lifecycle authority.
        sqlx::query(
            "UPDATE projects SET archived = TRUE, updated_at = $3
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        // Stop the scheduler at the source: a disabled schedule is not
        // scanned by `enqueue_due_slots`.
        sqlx::query(
            "UPDATE collection_schedules SET enabled = FALSE, updated_at = $3
              WHERE tenant_id = $1 AND project_id = $2 AND enabled = TRUE",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        Self::log_event(
            &mut tx,
            tenant,
            project,
            from,
            LifecycleState::Archived,
            actor,
            reason,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(LifecycleState::Archived)
    }

    /// Unarchive: re-enable collection. Refuses on a deleted project.
    /// Schedules are re-enabled with `next_run_at` pushed to now so a long
    /// archived period does not replay a backlog of missed slots.
    pub async fn unarchive(
        &self,
        tenant: TenantId,
        project: ProjectId,
        actor: &str,
    ) -> Result<LifecycleState, LifecycleError> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let from = Self::lock_state(&mut tx, tenant, project).await?;
        if from == LifecycleState::Deleted {
            tx.rollback().await.ok();
            return Err(LifecycleError::Deleted);
        }
        Self::write_state(
            &mut tx,
            tenant,
            project,
            LifecycleState::Active,
            actor,
            "",
            now,
        )
        .await?;
        sqlx::query(
            "UPDATE projects SET archived = FALSE, updated_at = $3
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE collection_schedules
                SET enabled = TRUE,
                    next_run_at = GREATEST(next_run_at, $3),
                    updated_at = $3
              WHERE tenant_id = $1 AND project_id = $2 AND enabled = FALSE",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        Self::log_event(
            &mut tx,
            tenant,
            project,
            from,
            LifecycleState::Active,
            actor,
            "",
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(LifecycleState::Active)
    }

    /// Delete: terminal. Stops collection, cancels not-yet-started work,
    /// drops rebuildable projections, and tombstones every claim so
    /// delivery is suppressed immediately (suppression does NOT wait for
    /// editorial approval or for evidence bytes to be purged).
    pub async fn delete(
        &self,
        tenant: TenantId,
        project: ProjectId,
        actor: &str,
        reason: &str,
    ) -> Result<DeletionReport, LifecycleError> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let from = Self::lock_state(&mut tx, tenant, project).await?;
        if from == LifecycleState::Deleted {
            // Idempotent: already deleted stays deleted, reported as no-op.
            tx.rollback().await.ok();
            return Ok(DeletionReport::default());
        }
        Self::write_state(
            &mut tx,
            tenant,
            project,
            LifecycleState::Deleted,
            actor,
            reason,
            now,
        )
        .await?;

        let schedules_disabled = sqlx::query(
            "UPDATE collection_schedules SET enabled = FALSE, updated_at = $3
              WHERE tenant_id = $1 AND project_id = $2 AND enabled = TRUE",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        // Cancel QUEUED work only. A 'running' job keeps its row: its worker
        // is fenced and its completion is already rejected once the lifecycle
        // guard refuses re-claim, and rewriting a running row here would race
        // with that worker's own transaction.
        let jobs_cancelled = sqlx::query(
            "UPDATE collection_jobs
                SET state = 'failed', last_error = 'project deleted', finished_at = $3, updated_at = $3
              WHERE tenant_id = $1 AND project_id = $2 AND state = 'queued'",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        // Rebuildable retrieval projections: drop them. SQL stays canonical,
        // so these can always be re-derived — and must not answer queries
        // for a deleted project in the meantime. Literal statements (not a
        // formatted table name) so sqlx's injection audit stays in force.
        let mut projections_dropped =
            sqlx::query("DELETE FROM claim_fts WHERE tenant_id = $1 AND project_id = $2")
                .bind(*tenant.as_uuid())
                .bind(*project.as_uuid())
                .execute(&mut *tx)
                .await?
                .rows_affected();
        projections_dropped +=
            sqlx::query("DELETE FROM evidence_fts WHERE tenant_id = $1 AND project_id = $2")
                .bind(*tenant.as_uuid())
                .bind(*project.as_uuid())
                .execute(&mut *tx)
                .await?
                .rows_affected();
        // The reference index holds collected text too;
        // a deleted project's must
        // not be searchable. Its state rows go with it, so a restore
        // re-indexes from the ledger.
        projections_dropped +=
            sqlx::query("DELETE FROM reference_entries WHERE tenant_id = $1 AND project_id = $2")
                .bind(*tenant.as_uuid())
                .bind(*project.as_uuid())
                .execute(&mut *tx)
                .await?
                .rows_affected();
        sqlx::query("DELETE FROM reference_index_state WHERE tenant_id = $1 AND project_id = $2")
            .bind(*tenant.as_uuid())
            .bind(*project.as_uuid())
            .execute(&mut *tx)
            .await?;

        // Tombstone every claim: this is what makes answers/citations/exports
        // stop serving the content, independent of release pointers and of
        // whether the evidence bytes still exist on disk.
        let claims_tombstoned = sqlx::query(
            r#"
            INSERT INTO claim_tombstones (tenant_id, project_id, claim_id, revoked_at)
            SELECT c.tenant_id, c.project_id, c.id, $3
              FROM claims c
             WHERE c.tenant_id = $1 AND c.project_id = $2
            ON CONFLICT (tenant_id, project_id, claim_id) DO NOTHING
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        Self::log_event(
            &mut tx,
            tenant,
            project,
            from,
            LifecycleState::Deleted,
            actor,
            reason,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(DeletionReport {
            schedules_disabled,
            jobs_cancelled,
            projections_dropped,
            claims_tombstoned,
        })
    }

    // -- internals ---------------------------------------------------------

    /// Read the current state with the project row locked, so two concurrent
    /// transitions serialize instead of both reading `active`.
    async fn lock_state(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        tenant: TenantId,
        project: ProjectId,
    ) -> Result<LifecycleState, LifecycleError> {
        let exists: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM projects WHERE tenant_id = $1 AND id = $2 FOR UPDATE")
                .bind(*tenant.as_uuid())
                .bind(*project.as_uuid())
                .fetch_optional(&mut **tx)
                .await?;
        if exists.is_none() {
            return Err(LifecycleError::NotFound);
        }
        let state: Option<String> = sqlx::query_scalar(
            "SELECT state FROM project_lifecycle
              WHERE tenant_id = $1 AND project_id = $2 FOR UPDATE",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .fetch_optional(&mut **tx)
        .await?;
        match state {
            None => Ok(LifecycleState::Active),
            Some(s) => LifecycleState::parse(&s).ok_or(LifecycleError::UnknownState(s)),
        }
    }

    async fn write_state(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        tenant: TenantId,
        project: ProjectId,
        to: LifecycleState,
        actor: &str,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<(), LifecycleError> {
        let archived_at = matches!(to, LifecycleState::Archived).then_some(now);
        let deleted_at = matches!(to, LifecycleState::Deleted).then_some(now);
        sqlx::query(
            r#"
            INSERT INTO project_lifecycle
                (tenant_id, project_id, state, changed_by, reason, archived_at, deleted_at, updated_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
            ON CONFLICT (tenant_id, project_id) DO UPDATE
               SET state = EXCLUDED.state,
                   changed_by = EXCLUDED.changed_by,
                   reason = EXCLUDED.reason,
                   -- Keep the ORIGINAL archive/delete timestamps when a later
                   -- transition does not set them (history is not rewritten).
                   archived_at = COALESCE(EXCLUDED.archived_at, project_lifecycle.archived_at),
                   deleted_at = COALESCE(EXCLUDED.deleted_at, project_lifecycle.deleted_at),
                   updated_at = EXCLUDED.updated_at
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(to.as_str())
        .bind(actor)
        .bind(reason)
        .bind(archived_at)
        .bind(deleted_at)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn log_event(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        tenant: TenantId,
        project: ProjectId,
        from: LifecycleState,
        to: LifecycleState,
        actor: &str,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<(), LifecycleError> {
        sqlx::query(
            r#"
            INSERT INTO project_lifecycle_events
                (tenant_id, project_id, id, from_state, to_state, changed_by, reason, occurred_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
            "#,
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(Uuid::new_v4())
        .bind(from.as_str())
        .bind(to.as_str())
        .bind(actor)
        .bind(reason)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archived_still_delivers_but_never_collects() {
        // Archiving stops collection without hiding already-approved history.
        assert!(LifecycleState::Archived.allows_delivery());
        assert!(!LifecycleState::Archived.allows_collection());
        // Deleted stops both.
        assert!(!LifecycleState::Deleted.allows_delivery());
        assert!(!LifecycleState::Deleted.allows_collection());
        // Active allows both.
        assert!(LifecycleState::Active.allows_delivery());
        assert!(LifecycleState::Active.allows_collection());
    }

    #[test]
    fn state_strings_round_trip_and_unknown_is_rejected() {
        for s in [
            LifecycleState::Active,
            LifecycleState::Archived,
            LifecycleState::Deleted,
        ] {
            assert_eq!(LifecycleState::parse(s.as_str()), Some(s));
        }
        // An unrecognised stored value must NOT silently become "active".
        assert_eq!(LifecycleState::parse("purged"), None);
        assert_eq!(LifecycleState::parse(""), None);
    }
}
