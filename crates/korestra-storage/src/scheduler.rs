// SPDX-License-Identifier: Apache-2.0
//! Scheduler tick.
//!
//! Provided the pure scheduling math (`due_slots`) and the idempotent
//! `enqueue_slot`, but no code called them on a wall-clock tick, so jobs never
//! materialized from schedules. This module is that tick: for every enabled
//! schedule whose `next_run_at` has passed, enqueue the bounded set of missed
//! slots and advance `next_run_at` strictly forward — all inside one
//! transaction per schedule so a crash cannot enqueue a slot twice.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::jobs::{due_slots, JobError, ScheduleMode};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnqueueOutcome {
    pub schedules_scanned: usize,
    pub jobs_enqueued: usize,
    /// Missed slots collapsed into the single catch-up run. Observable so a
    /// long offline period is never mistaken for "nothing was missed".
    pub slots_coalesced: usize,
}

type DueScheduleRow = (
    uuid::Uuid,
    uuid::Uuid,
    uuid::Uuid,
    String,
    i32,
    Option<i32>,
    DateTime<Utc>,
);

/// One scheduler tick. `max_catch_up` bounds missed slots per schedule (so a
/// long offline period cannot enqueue an unbounded backlog). Returns how many
/// schedules were inspected and how many jobs were newly created.
///
/// Coalescing: the durable store allows at most ONE active job per source
/// (`uq_jobs_active_per_source`). A single collection pass observes the
/// current source state, so missed slots are coalesced into one run for the
/// most recent slot rather than replayed N times; `slots_coalesced` records
/// how many older slots were absorbed. `next_run_at` always advances past
/// `now` so the schedule does not re-fire for the same window.
pub async fn enqueue_due_slots(
    pool: &PgPool,
    now: DateTime<Utc>,
    max_catch_up: usize,
    max_attempts: i32,
) -> Result<EnqueueOutcome, JobError> {
    // Claim due schedules and lock them for the duration of the tick.
    // Lifecycle guard: only ACTIVE projects materialize jobs.
    // `enabled = FALSE` already covers the archive path (archiving disables
    // the schedule rows in the same transaction), but this predicate is the
    // authority — so a schedule row that is somehow left enabled on an
    // archived/deleted project still cannot enqueue work.
    let due: Vec<DueScheduleRow> = sqlx::query_as(
        r#"
            SELECT s.tenant_id, s.project_id, s.source_id, s.mode, s.preferred_minute_utc,
                   s.interval_minutes, s.next_run_at
              FROM collection_schedules s
              LEFT JOIN project_lifecycle l
                     ON l.tenant_id = s.tenant_id AND l.project_id = s.project_id
             WHERE s.enabled = TRUE
               AND COALESCE(l.state, 'active') = 'active'
               AND s.next_run_at <= $1
             ORDER BY s.next_run_at ASC
            "#,
    )
    .bind(now)
    .fetch_all(pool)
    .await?;

    let mut outcome = EnqueueOutcome::default();
    for (tenant_id, project_id, source_id, mode, preferred, interval, next_run_at) in due {
        outcome.schedules_scanned += 1;
        let mode = ScheduleMode::parse(&mode)?;
        let (slots, advanced) =
            due_slots(mode, preferred, interval, next_run_at, now, max_catch_up)?;

        let mut tx = pool.begin().await?;
        // Lock this schedule row so concurrent ticks cannot double-enqueue.
        let locked: Option<(DateTime<Utc>,)> = sqlx::query_as(
            r#"
            SELECT next_run_at FROM collection_schedules
             WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3 AND enabled = TRUE
             FOR UPDATE
            "#,
        )
        .bind(tenant_id)
        .bind(project_id)
        .bind(source_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((current_next,)) = locked else {
            tx.rollback().await.ok();
            continue;
        };
        if current_next != next_run_at {
            // Another tick already advanced it; skip without enqueuing.
            tx.rollback().await.ok();
            continue;
        }
        // Enqueue the MOST RECENT missed slot first; older slots collide on the
        // one-active-run-per-source index and are recorded as coalesced.
        for slot in slots.iter().rev() {
            let id = uuid::Uuid::new_v4();
            let inserted: Option<(uuid::Uuid,)> = sqlx::query_as(
                r#"
                INSERT INTO collection_jobs
                    (tenant_id, project_id, source_id, id, scheduled_for, state, attempt,
                     max_attempts, created_at, updated_at)
                VALUES ($1,$2,$3,$4,$5,'queued',0,$6,$7,$7)
                ON CONFLICT DO NOTHING
                RETURNING id
                "#,
            )
            .bind(tenant_id)
            .bind(project_id)
            .bind(source_id)
            .bind(id)
            .bind(*slot)
            .bind(max_attempts)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
            if inserted.is_some() {
                outcome.jobs_enqueued += 1;
            } else {
                // Blocked by the one-active-run-per-source index (or a slot
                // already queued): this missed slot is absorbed by the run
                // that is already active/pending.
                outcome.slots_coalesced += 1;
            }
        }
        sqlx::query(
            r#"
            UPDATE collection_schedules
               SET next_run_at = $1, updated_at = $2
             WHERE tenant_id=$3 AND project_id=$4 AND source_id=$5
            "#,
        )
        .bind(advanced)
        .bind(now)
        .bind(tenant_id)
        .bind(project_id)
        .bind(source_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(outcome)
}
