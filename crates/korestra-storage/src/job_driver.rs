// SPDX-License-Identifier: Apache-2.0
//! The job driver (`JobRunner`).
//!
//! The job store exposed `claim_next`/`complete`/`fail`, but nothing in the
//! application ever drove them; health therefore read seeded rows. This module
//! is the missing execution loop: it claims due jobs under a lease, asks a
//! [`SourceExecutor`] to observe the source, and commits the outcome through
//! the store's fencing-checked transaction.
//!
//! Invariants preserved:
//! - The driver NEVER advances a checkpoint by itself; only
//!   [`PgJobStore::complete`] does, and only with a non-empty evidence ref.
//! - An expired provider cursor is terminal (dead-lettered) with an explicit
//!   `cursor_unavailable` gap: a full re-bootstrap is an editorial/operational
//!   decision, not something a blind retry may fake.
//! - A transient failure re-queues with backoff and leaves the cursor intact.
//! - At-least-once: a crash after claim leaves a lease that later reclaims.

use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::jobs::{backoff_delay, ClaimedJob, JobError, PgJobStore};

/// What one successful observation produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobOutcome {
    /// Non-empty content-addressed evidence reference for this run.
    pub evidence_ref: String,
    /// New cursor to persist alongside the evidence; `None` = none to advance.
    pub cursor_after: Option<String>,
    /// The run stopped at a per-run bound and the cursor continues it: the
    /// driver queues the next chunk of this source at once instead of
    /// waiting for its interval.
    pub more: bool,
    /// Items this run observed (for the Activity page; never content).
    pub items: usize,
}

/// Recoverable vs terminal execution failures, classified at the source edge.
#[derive(Debug, thiserror::Error)]
pub enum JobExecError {
    /// Provider recycled/expired the cursor. Terminal: requires an explicit
    /// re-bootstrap; retrying with the same cursor cannot succeed.
    #[error("cursor_unavailable: {0}")]
    CursorUnavailable(String),
    /// Transport/rate/5xx-style failure: retry with backoff.
    #[error("transient: {0}")]
    Transient(String),
    /// Unrecoverable configuration/authorization error: dead-letter.
    #[error("fatal: {0}")]
    Fatal(String),
}

/// The source-observation port. Implemented by a connector-backed adapter in
/// `korestra-api` (storage must not depend on connector crates).
#[async_trait::async_trait]
pub trait SourceExecutor: Send + Sync {
    async fn execute(
        &self,
        job: &ClaimedJob,
        cursor_before: Option<&str>,
    ) -> Result<JobOutcome, JobExecError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunReport {
    /// Jobs considered in this pass (claimed).
    pub processed: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub dead_lettered: usize,
    /// Jobs another worker took over mid-run (their lease was lost).
    pub lost: usize,
    /// Sources that stopped at a per-run bound and had their next chunk
    /// queued at once.
    pub continued: usize,
    /// True when no job was due at all (distinct from "processed and failed").
    pub idle: bool,
}

impl RunReport {
    fn idle() -> Self {
        Self {
            idle: true,
            ..Default::default()
        }
    }
}

pub struct JobRunner {
    store: Arc<PgJobStore>,
    executor: Arc<dyn SourceExecutor>,
    owner: String,
    lease_secs: i64,
}

impl JobRunner {
    pub fn new(
        store: Arc<PgJobStore>,
        executor: Arc<dyn SourceExecutor>,
        owner: String,
        lease_secs: i64,
    ) -> Self {
        Self {
            store,
            executor,
            owner,
            lease_secs,
        }
    }

    /// Claim and execute up to `max_jobs` due jobs. Returns after the queue is
    /// drained or the bound is reached (no unbounded loop).
    ///
    /// `now` is the pass's clock at its start; every claim and commit uses
    /// that clock advanced by the real time elapsed since, so a long pass
    /// never hands a job a lease that has already expired.
    pub async fn run_due(
        &self,
        max_jobs: usize,
        now: DateTime<Utc>,
    ) -> Result<RunReport, JobError> {
        let wall_start = Utc::now();
        let clock = move || now + (Utc::now() - wall_start);
        let mut report = RunReport::default();
        // One chunk per source per pass: a large source's next chunk is due
        // at once, but it waits for the next pass so a pass (a command, a
        // worker tick) returns promptly and other sources are not starved.
        let mut seen: Vec<uuid::Uuid> = Vec::new();
        for _ in 0..max_jobs {
            let Some(job) = self
                .store
                .claim_next_excluding(&self.owner, self.lease_secs, clock(), &seen)
                .await?
            else {
                break;
            };
            seen.push(*job.source_id.as_uuid());
            report.processed += 1;
            let cursor_before = self
                .store
                .checkpoint(job.tenant_id, job.project_id, job.source_id)
                .await?;
            let Some(outcome) = self
                .execute_with_lease(&job, cursor_before.as_deref())
                .await
            else {
                eprintln!(
                    "collection: another worker took over job {} (its lease was lost); this run stopped",
                    job.id
                );
                report.lost += 1;
                continue;
            };
            match outcome {
                Ok(JobOutcome {
                    evidence_ref,
                    cursor_after,
                    more,
                    ..
                }) => {
                    match self
                        .store
                        .complete(
                            &job,
                            &self.owner,
                            job.fencing_token,
                            cursor_after.as_deref(),
                            &evidence_ref,
                            clock(),
                        )
                        .await
                    {
                        Ok(()) => {}
                        Err(JobError::LeaseLost(id)) => {
                            eprintln!(
                                "collection: another worker took over job {id} before it could be committed; its result was not recorded"
                            );
                            report.lost += 1;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                    report.succeeded += 1;
                    if more {
                        // The source stopped at a per-run bound: read the
                        // next chunk now, not at the next interval. Other
                        // due sources are older slots, so they go first.
                        let at = clock();
                        self.store
                            .enqueue_slot(
                                job.tenant_id,
                                job.project_id,
                                job.source_id,
                                at,
                                job.max_attempts,
                                at,
                            )
                            .await?;
                        report.continued += 1;
                    }
                }
                Err(err) => {
                    let now = clock();
                    let (message, retry_after, terminal) = match &err {
                        JobExecError::CursorUnavailable(reason) => {
                            (format!("cursor_unavailable: {reason}"), None, true)
                        }
                        JobExecError::Fatal(reason) => (format!("fatal: {reason}"), None, true),
                        JobExecError::Transient(reason) => {
                            let attempt = job.attempt.max(0);
                            (
                                format!("transient: {reason}"),
                                Some(now + backoff_delay(attempt, 30, 3600)),
                                false,
                            )
                        }
                    };
                    let recorded = if terminal {
                        self.store
                            .fail_terminal(&job, &self.owner, job.fencing_token, &message, now)
                            .await
                            .map(|_| report.dead_lettered += 1)
                    } else {
                        self.store
                            .fail(
                                &job,
                                &self.owner,
                                job.fencing_token,
                                &message,
                                retry_after,
                                now,
                            )
                            .await
                            .map(|_| ())
                    };
                    match recorded {
                        Ok(()) => report.failed += 1,
                        Err(JobError::LeaseLost(id)) => {
                            eprintln!(
                                "collection: another worker took over job {id}; its failure was not recorded"
                            );
                            report.lost += 1;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        report.idle = report.processed == 0;
        Ok(report)
    }

    /// Run the executor while renewing the job's lease every third of its
    /// length. `None` when the lease was lost mid-run: the job belongs to
    /// another worker now and this run must not commit anything.
    async fn execute_with_lease(
        &self,
        job: &ClaimedJob,
        cursor_before: Option<&str>,
    ) -> Option<Result<JobOutcome, JobExecError>> {
        let (lost_tx, lost_rx) = tokio::sync::oneshot::channel::<()>();
        let heartbeat = {
            let store = self.store.clone();
            let job = job.clone();
            let owner = self.owner.clone();
            let lease_secs = self.lease_secs.max(1);
            let every = std::time::Duration::from_millis((lease_secs as u64 * 1000 / 3).max(200));
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(every).await;
                    match store
                        .renew_lease(&job, &owner, job.fencing_token, lease_secs, Utc::now())
                        .await
                    {
                        Ok(()) => {}
                        Err(JobError::LeaseLost(_)) => {
                            let _ = lost_tx.send(());
                            return;
                        }
                        // A database blip: keep trying; the lease still has
                        // two thirds of its length left.
                        Err(e) => {
                            eprintln!("collection: lease renewal for job {} failed: {e}", job.id)
                        }
                    }
                }
            })
        };
        let result = tokio::select! {
            r = self.executor.execute(job, cursor_before) => Some(r),
            _ = lost_rx => None,
        };
        heartbeat.abort();
        result
    }
}

/// Convenience for a pass that had nothing to do.
pub fn idle_report() -> RunReport {
    RunReport::idle()
}
