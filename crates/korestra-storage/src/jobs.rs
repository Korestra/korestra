// SPDX-License-Identifier: Apache-2.0
//! Durable collection jobs, scheduling, leases and checkpoints.
//!
//! - Scheduling: a daily preferred UTC slot or a rolling interval, with a
//!   bounded, deterministic catch-up of missed slots.
//! - Execution: at-least-once jobs with leases, fencing tokens and backoff.
//! - Invariant: a job's cursor advances ONLY together with an evidence
//!   reference — enforced both in code and by a schema CHECK constraint.
//! - Partial success: jobs and checkpoints are per-source, so a source that
//!   succeeds keeps its advanced cursor while another source retries.

use std::sync::Mutex;

use chrono::{DateTime, Duration, TimeZone, Utc};
use korestra_domain::{ProjectId, SourceId, TenantId};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

/// Injectable clock so scheduling/catch-up is testable without sleeping.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Test clock: set and jump time explicitly (clock/DST-jump cases).
#[derive(Debug)]
pub struct TestClock {
    now: Mutex<DateTime<Utc>>,
}

impl TestClock {
    pub fn at(now: DateTime<Utc>) -> Self {
        Self {
            now: Mutex::new(now),
        }
    }
    pub fn set(&self, now: DateTime<Utc>) {
        *self.now.lock().unwrap_or_else(|e| e.into_inner()) = now;
    }
    pub fn advance(&self, by: Duration) {
        let mut g = self.now.lock().unwrap_or_else(|e| e.into_inner());
        *g += by;
    }
}

impl Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error("database: {0}")]
    Database(String),
    #[error("schedule invalid: {0}")]
    InvalidSchedule(String),
    #[error("lease lost or fencing token mismatch for job {0}")]
    LeaseLost(Uuid),
    #[error("cursor advance requires a stored evidence reference")]
    MissingEvidence,
    #[error("job not found")]
    NotFound,
}

impl From<sqlx::Error> for JobError {
    fn from(e: sqlx::Error) -> Self {
        JobError::Database(e.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleMode {
    Daily,
    Interval,
}

impl ScheduleMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ScheduleMode::Daily => "daily",
            ScheduleMode::Interval => "interval",
        }
    }
    pub fn parse(s: &str) -> Result<Self, JobError> {
        match s {
            "daily" => Ok(ScheduleMode::Daily),
            "interval" => Ok(ScheduleMode::Interval),
            other => Err(JobError::InvalidSchedule(format!("unknown mode {other}"))),
        }
    }
}

/// Compute the next run at/after `from` for a schedule.
///
/// Daily: the next occurrence of `preferred_minute_utc` (minutes past midnight
/// UTC) strictly after `from`. Interval: `from + interval_minutes`. All math is
/// in UTC, so a DST transition in any local zone cannot silently skip a run.
pub fn next_run_after(
    mode: ScheduleMode,
    preferred_minute_utc: i32,
    interval_minutes: Option<i32>,
    from: DateTime<Utc>,
) -> Result<DateTime<Utc>, JobError> {
    match mode {
        ScheduleMode::Daily => {
            if !(0..1440).contains(&preferred_minute_utc) {
                return Err(JobError::InvalidSchedule(
                    "preferred_minute_utc out of range".into(),
                ));
            }
            let base = from
                .date_naive()
                .and_hms_opt(0, 0, 0)
                .ok_or_else(|| JobError::InvalidSchedule("bad date".into()))?;
            let today =
                Utc.from_utc_datetime(&base) + Duration::minutes(preferred_minute_utc as i64);
            if today > from {
                Ok(today)
            } else {
                Ok(today + Duration::days(1))
            }
        }
        ScheduleMode::Interval => {
            let mins = interval_minutes
                .filter(|m| *m >= 1)
                .ok_or_else(|| JobError::InvalidSchedule("interval_minutes required".into()))?;
            Ok(from + Duration::minutes(mins as i64))
        }
    }
}

/// Bounded catch-up: the list of missed run slots at/after `next_run_at` up to
/// `now`, capped at `cap` (oldest first) plus the next run after `now`.
///
/// When more than `cap` slots were missed, only the most recent `cap` are
/// returned so the caller never queues an unbounded backlog.
pub fn due_slots(
    mode: ScheduleMode,
    preferred_minute_utc: i32,
    interval_minutes: Option<i32>,
    next_run_at: DateTime<Utc>,
    now: DateTime<Utc>,
    cap: usize,
) -> Result<(Vec<DateTime<Utc>>, DateTime<Utc>), JobError> {
    if cap == 0 {
        return Err(JobError::InvalidSchedule("cap must be >= 1".into()));
    }
    let mut slots = std::collections::VecDeque::with_capacity(cap.min(1024));
    let mut cursor = next_run_at;
    while cursor <= now {
        if slots.len() == cap {
            slots.pop_front();
        }
        slots.push_back(cursor);
        cursor = next_run_after(mode, preferred_minute_utc, interval_minutes, cursor)?;
    }
    Ok((slots.into_iter().collect(), cursor))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionSchedule {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub source_id: SourceId,
    pub mode: ScheduleMode,
    pub preferred_minute_utc: i32,
    pub interval_minutes: Option<i32>,
    pub timezone_label: String,
    pub enabled: bool,
    pub next_run_at: DateTime<Utc>,
}

type ClaimRow = (
    Uuid,
    Uuid,
    Uuid,
    Uuid,
    i64,
    i32,
    Option<String>,
    DateTime<Utc>,
    i32,
);
type StatusRow = (
    Uuid,
    String,
    i32,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedJob {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub source_id: SourceId,
    pub id: Uuid,
    pub fencing_token: i64,
    pub attempt: i32,
    pub cursor_before: Option<String>,
    pub scheduled_for: DateTime<Utc>,
    pub max_attempts: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobStatus {
    pub id: Uuid,
    pub state: String,
    pub attempt: i32,
    pub cursor_after: Option<String>,
    pub evidence_ref: Option<String>,
    pub last_error: Option<String>,
    pub lease_owner: Option<String>,
    pub fencing_token: i64,
}

#[derive(Clone)]
pub struct PgJobStore {
    pool: PgPool,
}

impl PgJobStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn upsert_schedule(
        &self,
        s: &CollectionSchedule,
        now: DateTime<Utc>,
    ) -> Result<(), JobError> {
        sqlx::query(
            r#"
            INSERT INTO collection_schedules
                (tenant_id, project_id, source_id, mode, preferred_minute_utc, interval_minutes,
                 timezone_label, enabled, next_run_at, created_at, updated_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$10)
            ON CONFLICT (tenant_id, project_id, source_id) DO UPDATE
              SET mode = EXCLUDED.mode,
                  preferred_minute_utc = EXCLUDED.preferred_minute_utc,
                  interval_minutes = EXCLUDED.interval_minutes,
                  timezone_label = EXCLUDED.timezone_label,
                  enabled = EXCLUDED.enabled,
                  next_run_at = EXCLUDED.next_run_at,
                  updated_at = EXCLUDED.updated_at
            "#,
        )
        .bind(*s.tenant_id.as_uuid())
        .bind(*s.project_id.as_uuid())
        .bind(*s.source_id.as_uuid())
        .bind(s.mode.as_str())
        .bind(s.preferred_minute_utc)
        .bind(s.interval_minutes)
        .bind(&s.timezone_label)
        .bind(s.enabled)
        .bind(s.next_run_at)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Enqueue one job for a scheduled slot. Idempotent: a repeated call for the
    /// same slot returns `None` (no duplicate job, no duplicate active run).
    pub async fn enqueue_slot(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        source_id: SourceId,
        scheduled_for: DateTime<Utc>,
        max_attempts: i32,
        now: DateTime<Utc>,
    ) -> Result<Option<Uuid>, JobError> {
        let id = Uuid::new_v4();
        let row: Option<(Uuid,)> = sqlx::query_as(
            r#"
            INSERT INTO collection_jobs
                (tenant_id, project_id, source_id, id, scheduled_for, state, attempt, max_attempts,
                 created_at, updated_at)
            VALUES ($1,$2,$3,$4,$5,'queued',0,$6,$7,$7)
            ON CONFLICT DO NOTHING
            RETURNING id
            "#,
        )
        .bind(*tenant_id.as_uuid())
        .bind(*project_id.as_uuid())
        .bind(*source_id.as_uuid())
        .bind(id)
        .bind(scheduled_for)
        .bind(max_attempts)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(id,)| id))
    }

    /// Claim the oldest claimable job: a queued job whose slot and backoff have
    /// elapsed, or a running job whose lease expired (stale worker). Claiming
    /// increments the fencing token so a stale worker cannot complete it.
    ///
    /// Lifecycle guard: a job is claimable ONLY while its project is
    /// `active`. Archiving or deleting a project therefore stops work that is
    /// already queued and prevents a stale (lease-expired) running job from
    /// being reclaimed — which is what makes "archive stops jobs" true rather
    /// than merely "archive stops scheduling". A project with no lifecycle row
    /// is treated as active (nobody ever archived it).
    pub async fn claim_next(
        &self,
        owner: &str,
        lease_secs: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<ClaimedJob>, JobError> {
        self.claim_next_excluding(owner, lease_secs, now, &[]).await
    }

    /// `claim_next`, skipping the given sources — a pass reads one chunk of
    /// a source and leaves its next chunk to the next pass.
    pub async fn claim_next_excluding(
        &self,
        owner: &str,
        lease_secs: i64,
        now: DateTime<Utc>,
        exclude_sources: &[Uuid],
    ) -> Result<Option<ClaimedJob>, JobError> {
        let expires = now + Duration::seconds(lease_secs);
        let row: Option<ClaimRow> = sqlx::query_as(
            r#"
                WITH candidate AS (
                    SELECT j.tenant_id, j.project_id, j.source_id, j.id, j.state AS prev_state
                    FROM collection_jobs j
                    LEFT JOIN project_lifecycle l
                           ON l.tenant_id = j.tenant_id AND l.project_id = j.project_id
                    WHERE COALESCE(l.state, 'active') = 'active'
                      AND ((j.state = 'queued'
                            AND j.scheduled_for <= $1
                            AND (j.retry_after IS NULL OR j.retry_after <= $1))
                        OR (j.state = 'running' AND j.lease_expires_at < $1
                            AND j.attempt < j.max_attempts))
                      AND NOT (j.source_id = ANY($4))
                    ORDER BY j.scheduled_for ASC
                    FOR UPDATE OF j SKIP LOCKED
                    LIMIT 1
                )
                UPDATE collection_jobs j
                   SET state = 'running',
                       lease_owner = $2,
                       lease_expires_at = $3,
                       fencing_token = j.fencing_token + 1,
                       attempt = CASE WHEN c.prev_state = 'running' THEN j.attempt + 1 ELSE j.attempt END,
                       started_at = COALESCE(j.started_at, $1),
                       retry_after = NULL,
                       updated_at = $1
                  FROM candidate c
                 WHERE j.tenant_id = c.tenant_id
                   AND j.project_id = c.project_id
                   AND j.source_id = c.source_id
                   AND j.id = c.id
                RETURNING j.tenant_id, j.project_id, j.source_id, j.id, j.fencing_token,
                          j.attempt, j.cursor_before, j.scheduled_for, j.max_attempts
                "#,
        )
        .bind(now)
        .bind(owner)
        .bind(expires)
        .bind(exclude_sources)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(t, p, s, id, fencing, attempt, cursor, scheduled, max_attempts)| ClaimedJob {
                tenant_id: TenantId::from_uuid(t),
                project_id: ProjectId::from_uuid(p),
                source_id: SourceId::from_uuid(s),
                id,
                fencing_token: fencing,
                attempt,
                cursor_before: cursor,
                scheduled_for: scheduled,
                max_attempts,
            },
        ))
    }

    /// Extend a running job's lease while its worker is still working on it.
    /// Owner
    /// and fencing token are checked in SQL: once another worker has claimed
    /// the job this returns [`JobError::LeaseLost`] and the old worker must
    /// stop. A lease is only ever extended, never shortened.
    pub async fn renew_lease(
        &self,
        job: &ClaimedJob,
        owner: &str,
        fencing_token: i64,
        lease_secs: i64,
        now: DateTime<Utc>,
    ) -> Result<(), JobError> {
        let updated = sqlx::query(
            r#"
            UPDATE collection_jobs
               SET lease_expires_at = GREATEST(lease_expires_at, $1), updated_at = $2
             WHERE tenant_id = $3 AND project_id = $4 AND source_id = $5 AND id = $6
               AND state = 'running' AND lease_owner = $7 AND fencing_token = $8
            "#,
        )
        .bind(now + Duration::seconds(lease_secs))
        .bind(now)
        .bind(*job.tenant_id.as_uuid())
        .bind(*job.project_id.as_uuid())
        .bind(*job.source_id.as_uuid())
        .bind(job.id)
        .bind(owner)
        .bind(fencing_token)
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(JobError::LeaseLost(job.id));
        }
        Ok(())
    }

    /// Complete a job: records the cursor ONLY together with an evidence
    /// reference, then advances the per-source checkpoint in one transaction.
    pub async fn complete(
        &self,
        job: &ClaimedJob,
        owner: &str,
        fencing_token: i64,
        cursor_after: Option<&str>,
        evidence_ref: &str,
        now: DateTime<Utc>,
    ) -> Result<(), JobError> {
        if evidence_ref.trim().is_empty() {
            return Err(JobError::MissingEvidence);
        }
        if cursor_after.is_none() {
            // Nothing to advance; still record successful completion.
        }
        let mut tx = self.pool.begin().await?;
        let updated = sqlx::query(
            r#"
            UPDATE collection_jobs
               SET state = 'succeeded', cursor_after = $1, evidence_ref = $2,
                   lease_owner = NULL, lease_expires_at = NULL, finished_at = $3, updated_at = $3
             WHERE tenant_id = $4 AND project_id = $5 AND source_id = $6 AND id = $7
               AND state = 'running' AND lease_owner = $8 AND fencing_token = $9
            "#,
        )
        .bind(cursor_after)
        .bind(evidence_ref)
        .bind(now)
        .bind(*job.tenant_id.as_uuid())
        .bind(*job.project_id.as_uuid())
        .bind(*job.source_id.as_uuid())
        .bind(job.id)
        .bind(owner)
        .bind(fencing_token)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            tx.rollback().await.ok();
            return Err(JobError::LeaseLost(job.id));
        }
        if let Some(cursor) = cursor_after {
            sqlx::query(
                r#"
                INSERT INTO source_checkpoints
                    (tenant_id, project_id, source_id, cursor, evidence_count, advanced_at)
                VALUES ($1,$2,$3,$4,1,$5)
                ON CONFLICT (tenant_id, project_id, source_id) DO UPDATE
                  SET cursor = EXCLUDED.cursor,
                      evidence_count = source_checkpoints.evidence_count + 1,
                      advanced_at = EXCLUDED.advanced_at
                "#,
            )
            .bind(*job.tenant_id.as_uuid())
            .bind(*job.project_id.as_uuid())
            .bind(*job.source_id.as_uuid())
            .bind(cursor)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            r#"
            INSERT INTO ledger_outbox (tenant_id, project_id, id, event_type, payload, published, created_at)
            VALUES ($1,$2,$3,'job.succeeded',$4,FALSE,$5)
            "#,
        )
        .bind(*job.tenant_id.as_uuid())
        .bind(*job.project_id.as_uuid())
        .bind(Uuid::new_v4())
        .bind(serde_json::json!({ "job_id": job.id, "source_id": job.source_id, "evidence_ref": evidence_ref }))
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Fail a job: increments the attempt, applies backoff via `retry_after`,
    /// and dead-letters once `max_attempts` is reached. A stale worker's
    /// failure is rejected by the lease/fencing check.
    pub async fn fail(
        &self,
        job: &ClaimedJob,
        owner: &str,
        fencing_token: i64,
        error: &str,
        retry_after: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<String, JobError> {
        let max_attempts = job.max_attempts;
        let mut tx = self.pool.begin().await?;
        let row: Option<(i32,)> = sqlx::query_as(
            r#"
            UPDATE collection_jobs
               SET attempt = attempt + 1,
                   state = CASE WHEN attempt + 1 >= $1 THEN 'dead' ELSE 'queued' END,
                   finished_at = CASE WHEN attempt + 1 >= $1 THEN $4 ELSE finished_at END,
                   lease_owner = NULL,
                   lease_expires_at = NULL,
                   last_error = $2,
                   retry_after = $3,
                   updated_at = $4
             WHERE tenant_id = $5 AND project_id = $6 AND source_id = $7 AND id = $8
               AND state = 'running' AND lease_owner = $9 AND fencing_token = $10
            RETURNING attempt
            "#,
        )
        .bind(max_attempts)
        .bind(error)
        .bind(retry_after)
        .bind(now)
        .bind(*job.tenant_id.as_uuid())
        .bind(*job.project_id.as_uuid())
        .bind(*job.source_id.as_uuid())
        .bind(job.id)
        .bind(owner)
        .bind(fencing_token)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((attempt,)) = row else {
            tx.rollback().await.ok();
            return Err(JobError::LeaseLost(job.id));
        };
        sqlx::query(
            r#"
            INSERT INTO ledger_outbox (tenant_id, project_id, id, event_type, payload, published, created_at)
            VALUES ($1,$2,$3,'job.failed',$4,FALSE,$5)
            "#,
        )
        .bind(*job.tenant_id.as_uuid())
        .bind(*job.project_id.as_uuid())
        .bind(Uuid::new_v4())
        .bind(serde_json::json!({ "job_id": job.id, "attempt": attempt, "error": error }))
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let state = if attempt >= max_attempts {
            "dead"
        } else {
            "queued"
        };
        tx.commit().await?;
        Ok(state.to_string())
    }

    /// Terminal failure: dead-letter immediately regardless of remaining
    /// attempts. Used for `cursor_unavailable` (a retry with the same cursor
    /// cannot succeed) and fatal configuration/authorization errors. The
    /// lease/fencing check still applies, so a stale worker cannot dead-letter
    /// a job it no longer owns. The cursor is never touched.
    pub async fn fail_terminal(
        &self,
        job: &ClaimedJob,
        owner: &str,
        fencing_token: i64,
        error: &str,
        now: DateTime<Utc>,
    ) -> Result<(), JobError> {
        let mut tx = self.pool.begin().await?;
        let updated = sqlx::query(
            r#"
            UPDATE collection_jobs
               SET state = 'dead',
                   attempt = attempt + 1,
                   lease_owner = NULL,
                   lease_expires_at = NULL,
                   last_error = $1,
                   retry_after = NULL,
                   finished_at = $2,
                   updated_at = $2
             WHERE tenant_id = $3 AND project_id = $4 AND source_id = $5 AND id = $6
               AND state = 'running' AND lease_owner = $7 AND fencing_token = $8
            "#,
        )
        .bind(error)
        .bind(now)
        .bind(*job.tenant_id.as_uuid())
        .bind(*job.project_id.as_uuid())
        .bind(*job.source_id.as_uuid())
        .bind(job.id)
        .bind(owner)
        .bind(fencing_token)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            tx.rollback().await.ok();
            return Err(JobError::LeaseLost(job.id));
        }
        sqlx::query(
            r#"
            INSERT INTO ledger_outbox (tenant_id, project_id, id, event_type, payload, published, created_at)
            VALUES ($1,$2,$3,'job.dead',$4,FALSE,$5)
            "#,
        )
        .bind(*job.tenant_id.as_uuid())
        .bind(*job.project_id.as_uuid())
        .bind(Uuid::new_v4())
        .bind(serde_json::json!({ "job_id": job.id, "error": error }))
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn status(&self, job: &ClaimedJob) -> Result<JobStatus, JobError> {
        let row: Option<StatusRow> = sqlx::query_as(
                r#"
                SELECT id, state, attempt, cursor_after, evidence_ref, last_error, lease_owner, fencing_token
                  FROM collection_jobs
                 WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3 AND id = $4
                "#,
            )
            .bind(*job.tenant_id.as_uuid())
            .bind(*job.project_id.as_uuid())
            .bind(*job.source_id.as_uuid())
            .bind(job.id)
            .fetch_optional(&self.pool)
            .await?;
        let (id, state, attempt, cursor_after, evidence_ref, last_error, lease_owner, fencing) =
            row.ok_or(JobError::NotFound)?;
        Ok(JobStatus {
            id,
            state,
            attempt,
            cursor_after,
            evidence_ref,
            last_error,
            lease_owner,
            fencing_token: fencing,
        })
    }

    /// Current persisted cursor for a source (None until the first success).
    pub async fn checkpoint(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        source_id: SourceId,
    ) -> Result<Option<String>, JobError> {
        let row: Option<(String,)> = sqlx::query_as(
            r#"
            SELECT cursor FROM source_checkpoints
             WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3
            "#,
        )
        .bind(*tenant_id.as_uuid())
        .bind(*project_id.as_uuid())
        .bind(*source_id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(c,)| c))
    }

    pub async fn place_stage(
        &self,
        job: &ClaimedJob,
        stage: &str,
        state: &str,
        detail: serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<(), JobError> {
        sqlx::query(
            r#"
            INSERT INTO job_stages
                (tenant_id, project_id, source_id, job_id, stage, state, detail, started_at, finished_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$8)
            ON CONFLICT (tenant_id, project_id, source_id, job_id, stage) DO UPDATE
              SET state = EXCLUDED.state, detail = EXCLUDED.detail, finished_at = EXCLUDED.finished_at
            "#,
        )
        .bind(*job.tenant_id.as_uuid())
        .bind(*job.project_id.as_uuid())
        .bind(*job.source_id.as_uuid())
        .bind(job.id)
        .bind(stage)
        .bind(state)
        .bind(detail)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// Standard exponential backoff with a cap (used for 429/rate limits).
pub fn backoff_delay(attempt: i32, base_secs: i64, max_secs: i64) -> Duration {
    let exp = attempt.clamp(0, 20) as u32;
    let secs = base_secs.saturating_mul(1i64 << exp.min(20));
    Duration::seconds(secs.min(max_secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn daily_schedule_picks_next_preferred_slot() {
        // 02:00 today is before 06:00, so the next run is tomorrow 02:00.
        let next =
            next_run_after(ScheduleMode::Daily, 120, None, t("2026-09-11T06:00:00Z")).unwrap();
        assert_eq!(next, t("2026-09-12T02:00:00Z"));
    }

    #[test]
    fn daily_slot_rolls_forward_when_passed() {
        let next =
            next_run_after(ScheduleMode::Daily, 120, None, t("2026-09-11T06:00:00Z")).unwrap();
        assert_eq!(next, t("2026-09-12T02:00:00Z"));
        let next =
            next_run_after(ScheduleMode::Daily, 600, None, t("2026-09-11T06:00:00Z")).unwrap();
        assert_eq!(next, t("2026-09-11T10:00:00Z"));
    }

    #[test]
    fn interval_schedule_advances_by_interval() {
        let next = next_run_after(
            ScheduleMode::Interval,
            0,
            Some(30),
            t("2026-09-11T06:00:00Z"),
        )
        .unwrap();
        assert_eq!(next, t("2026-09-11T06:30:00Z"));
    }

    #[test]
    fn multiple_missed_days_are_capped_to_the_most_recent_slots() {
        // Daily at 02:00; last run 4 days ago; now 2 days later => 3 missed slots,
        // capped to the most recent 2.
        let next_run_at = t("2026-09-07T02:00:00Z");
        let now = t("2026-09-11T12:00:00Z");
        let (slots, next) = due_slots(ScheduleMode::Daily, 120, None, next_run_at, now, 2).unwrap();
        assert_eq!(slots.len(), 2, "capped to the most recent missed slots");
        assert_eq!(slots[0], t("2026-09-10T02:00:00Z"));
        assert_eq!(slots[1], t("2026-09-11T02:00:00Z"));
        assert_eq!(next, t("2026-09-12T02:00:00Z"));
    }

    #[test]
    fn clock_jump_forward_does_not_need_unbounded_slots() {
        let clock = TestClock::at(t("2026-09-11T00:00:00Z"));
        let start = clock.now();
        // Simulate a large forward jump (e.g. suspended laptop) of 400 days.
        clock.advance(Duration::days(400));
        let (slots, _next) =
            due_slots(ScheduleMode::Daily, 0, None, start, clock.now(), 7).unwrap();
        assert_eq!(slots.len(), 7, "catch-up is bounded");
    }

    #[test]
    fn clock_jump_backward_does_not_create_slots() {
        let clock = TestClock::at(t("2026-09-11T12:00:00Z"));
        let start = clock.now();
        clock.set(t("2026-09-11T06:00:00Z")); // a backward jump (NTP correction)
        let (slots, next) =
            due_slots(ScheduleMode::Daily, 600, None, start, clock.now(), 7).unwrap();
        assert!(slots.is_empty());
        assert_eq!(next, start, "next run is unchanged by a backward jump");
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        assert_eq!(backoff_delay(0, 60, 3600), Duration::seconds(60));
        assert_eq!(backoff_delay(1, 60, 3600), Duration::seconds(120));
        assert_eq!(backoff_delay(2, 60, 3600), Duration::seconds(240));
        assert!(backoff_delay(10, 60, 3600) <= Duration::seconds(3600));
    }

    #[test]
    fn invalid_schedules_are_rejected() {
        assert!(next_run_after(ScheduleMode::Daily, 2000, None, Utc::now()).is_err());
        assert!(next_run_after(ScheduleMode::Interval, 0, None, Utc::now()).is_err());
        assert!(due_slots(ScheduleMode::Daily, 0, None, Utc::now(), Utc::now(), 0).is_err());
    }
}
