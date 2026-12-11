// SPDX-License-Identifier: Apache-2.0
//! `JobRunner` DRIVES the durable job store against real PostgreSQL 18.
//!
//! These tests exercise it end to end:
//! - success persists evidence and advances the checkpoint atomically;
//! - an expired provider cursor produces an explicit gap and does NOT advance
//!   the checkpoint (never a silent full re-list masquerading as a delta);
//! - a transient failure re-queues with backoff and leaves the cursor untouched.
//!
//! The executor is a deterministic test double at the SOURCE boundary only; the
//! driver, store, transactions, fencing and checkpoints under test are real.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Duration, Utc};
use korestra_domain::*;
use korestra_storage::job_driver::{JobExecError, JobOutcome, JobRunner, SourceExecutor};
use korestra_storage::jobs::*;
use korestra_storage::ledger::*;
use korestra_storage::projects::PgProjectStore;
use sqlx::PgPool;

struct TempPostgres {
    dir: PathBuf,
    child: Child,
    pub pool: PgPool,
}

impl TempPostgres {
    async fn start() -> Result<Self, Box<dyn std::error::Error>> {
        let pg_bin_dir = if std::path::Path::new("/usr/lib/postgresql/18/bin/initdb").exists() {
            "/usr/lib/postgresql/18/bin"
        } else if std::path::Path::new("/usr/lib/postgresql/17/bin/initdb").exists() {
            "/usr/lib/postgresql/17/bin"
        } else {
            return Err("PostgreSQL binaries not found".into());
        };
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let base_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("target");
        let dir = base_dir.join(format!("test-pg-jobs-{timestamp}-{seq}"));
        std::fs::create_dir_all(&dir)?;
        let status = Command::new(format!("{pg_bin_dir}/initdb"))
            .arg("-D")
            .arg(&dir)
            .arg("--auth-local=trust")
            .arg("--auth-host=trust")
            .arg("-U")
            .arg("korestra")
            .output()?;
        if !status.status.success() {
            return Err(
                format!("initdb failed: {}", String::from_utf8_lossy(&status.stderr)).into(),
            );
        }
        // Ask the OS for a free port rather than deriving one from the pid.
        // This suite's old base (55600) was identical to
        // pg_collection_health_test's, so the two raced under
        // `cargo test --workspace`.
        let port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
            let free = probe.local_addr()?.port();
            drop(probe);
            free
        };
        let log_path = dir.join("pg.log");
        let log_file = std::fs::File::create(&log_path)?;
        let mut child = Command::new(format!("{pg_bin_dir}/postgres"))
            .arg("-D")
            .arg(&dir)
            .arg("-p")
            .arg(port.to_string())
            .arg("-k")
            .arg("/tmp")
            .arg("-h")
            .arg("127.0.0.1")
            .stdout(log_file.try_clone()?)
            .stderr(log_file)
            .spawn()?;
        let url = format!("postgres://korestra@127.0.0.1:{port}/postgres");
        let mut pool = None;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            if let Ok(Some(status)) = child.try_wait() {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                return Err(format!("Postgres exited with {status}: {log}").into());
            }
            if let Ok(p) = PgPool::connect(&url).await {
                if sqlx::query("SELECT 1").execute(&p).await.is_ok() {
                    pool = Some(p);
                    break;
                }
            }
        }
        let pool = match pool {
            Some(p) => p,
            None => {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                return Err(format!("Timeout waiting for postgres: {log}").into());
            }
        };
        Ok(Self { dir, child, pool })
    }
}

impl Drop for TempPostgres {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

async fn seed(pool: &PgPool) -> (TenantId, ProjectId, SourceId) {
    let store = PgLedgerStore::new(pool.clone());
    let proj_store = PgProjectStore::new(pool.clone());
    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Jobs Tenant".into(),
                Slug::parse(&format!("rn-{}", &tenant_id.to_string()[..8])).unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let project = Project::new(
        tenant_id,
        "Jobs Project".into(),
        Slug::parse(&format!("rnp-{}", &ProjectId::new().to_string()[..8])).unwrap(),
        "/srv/jobs",
        vec![],
        vec![],
    )
    .unwrap();
    proj_store.create_project(&project).await.unwrap();
    let source_id = SourceId::new();
    store
        .create_source(
            &Source::new(
                tenant_id,
                project.id,
                source_id,
                "fixture".into(),
                "jobs-source".into(),
                "acct-a".into(),
                None,
                serde_json::json!({}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    (tenant_id, project.id, source_id)
}

/// Test double at the source boundary: returns a scripted outcome.
struct ScriptedExecutor {
    outcome: std::sync::Mutex<OutcomeKind>,
}

enum OutcomeKind {
    Success {
        evidence_ref: String,
        cursor_after: Option<String>,
    },
    CursorExpired(String),
    Transient(String),
}

#[async_trait]
impl SourceExecutor for ScriptedExecutor {
    async fn execute(
        &self,
        _job: &ClaimedJob,
        _cursor_before: Option<&str>,
    ) -> Result<JobOutcome, JobExecError> {
        match &*self.outcome.lock().unwrap() {
            OutcomeKind::Success {
                evidence_ref,
                cursor_after,
            } => Ok(JobOutcome {
                evidence_ref: evidence_ref.clone(),
                cursor_after: cursor_after.clone(),
                more: false,
                items: 0,
            }),
            OutcomeKind::CursorExpired(reason) => {
                Err(JobExecError::CursorUnavailable(reason.clone()))
            }
            OutcomeKind::Transient(reason) => Err(JobExecError::Transient(reason.clone())),
        }
    }
}

/// A non-empty evidence ref must always accompany a cursor advance.
fn evidence_ref() -> String {
    format!(
        "{label}-obj://sha256/{}",
        "ab".repeat(32),
        label = korestra_domain::stored::label()
    )
}

async fn setup() -> (TempPostgres, PgJobStore, TenantId, ProjectId, SourceId) {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("migrations");
    let (t, p, s) = seed(&pg.pool).await;
    let store = PgJobStore::new(pg.pool.clone());
    (pg, store, t, p, s)
}

#[tokio::test]
async fn runner_success_persists_evidence_and_advances_checkpoint() {
    let (_pg, store, t, p, s) = setup().await;
    let now = Utc::now();
    store
        .enqueue_slot(t, p, s, now - Duration::minutes(1), 3, now)
        .await
        .unwrap();

    let executor = ScriptedExecutor {
        outcome: std::sync::Mutex::new(OutcomeKind::Success {
            evidence_ref: evidence_ref(),
            cursor_after: Some("cursor-1".into()),
        }),
    };
    let jobs = JobRunner::new(Arc::new(store), Arc::new(executor), "jobs-test".into(), 60);
    let report = jobs.run_due(10, now).await.unwrap();

    assert_eq!(report.succeeded, 1);
    assert_eq!(report.failed, 0);
    assert!(!report.idle, "a job was processed");
    // checkpoint advanced WITH evidence (the store enforces non-empty evidence)
    let runner_store = PgJobStore::new(_pg.pool.clone());
    assert_eq!(
        runner_store.checkpoint(t, p, s).await.unwrap(),
        Some("cursor-1".into())
    );
}

#[tokio::test]
async fn runner_expired_cursor_records_explicit_gap_and_does_not_advance() {
    let (pg, store, t, p, s) = setup().await;
    let now = Utc::now();
    // Seed a prior checkpoint the driver must NOT advance past.
    sqlx::query(
        "INSERT INTO source_checkpoints (tenant_id, project_id, source_id, cursor, evidence_count, advanced_at)
         VALUES ($1,$2,$3,'cursor-stale',1,$4)",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .bind(now)
    .execute(&pg.pool)
    .await
    .unwrap();
    let job_id = store
        .enqueue_slot(t, p, s, now - Duration::minutes(1), 3, now)
        .await
        .unwrap()
        .unwrap();

    let executor = ScriptedExecutor {
        outcome: std::sync::Mutex::new(OutcomeKind::CursorExpired(
            "provider recycled cursor".into(),
        )),
    };
    let jobs = JobRunner::new(
        Arc::new(store.clone()),
        Arc::new(executor),
        "jobs-test".into(),
        60,
    );
    let report = jobs.run_due(10, now).await.unwrap();

    assert_eq!(report.succeeded, 0);
    assert_eq!(report.failed, 1);
    // The stale cursor is preserved: expiry is NEVER a silent re-bootstrap.
    assert_eq!(
        store.checkpoint(t, p, s).await.unwrap(),
        Some("cursor-stale".into())
    );
    // The explicit gap is recorded on the job, not swallowed.
    let status = store
        .status(&ClaimedJob {
            tenant_id: t,
            project_id: p,
            source_id: s,
            id: job_id,
            fencing_token: 1,
            attempt: 0,
            cursor_before: None,
            scheduled_for: now,
            max_attempts: 3,
        })
        .await
        .unwrap();
    let err = status.last_error.unwrap_or_default();
    assert!(
        err.contains("cursor_unavailable"),
        "explicit gap must be recorded, got: {err:?}"
    );
}

#[tokio::test]
async fn runner_transient_failure_requeues_with_backoff_and_keeps_cursor() {
    let (pg, store, t, p, s) = setup().await;
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO source_checkpoints (tenant_id, project_id, source_id, cursor, evidence_count, advanced_at)
         VALUES ($1,$2,$3,'cursor-keep',1,$4)",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .bind(now)
    .execute(&pg.pool)
    .await
    .unwrap();
    store
        .enqueue_slot(t, p, s, now - Duration::minutes(1), 3, now)
        .await
        .unwrap();

    let executor = ScriptedExecutor {
        outcome: std::sync::Mutex::new(OutcomeKind::Transient("429 rate limited".into())),
    };
    let jobs = JobRunner::new(
        Arc::new(store.clone()),
        Arc::new(executor),
        "jobs-test".into(),
        60,
    );
    let report = jobs.run_due(10, now).await.unwrap();
    assert_eq!(report.failed, 1);
    assert_eq!(
        store.checkpoint(t, p, s).await.unwrap(),
        Some("cursor-keep".into())
    );
    // The job is re-queued (not dead) because max_attempts=3 was not reached.
    let (state, retry_after): (String, Option<chrono::DateTime<Utc>>) = sqlx::query_as(
        "SELECT state, retry_after FROM collection_jobs WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(state, "queued");
    assert!(retry_after.is_some(), "backoff must set retry_after");
}

#[tokio::test]
async fn runner_is_idle_when_no_job_is_due() {
    let (_pg, store, _t, _p, _s) = setup().await;
    let executor = ScriptedExecutor {
        outcome: std::sync::Mutex::new(OutcomeKind::Success {
            evidence_ref: evidence_ref(),
            cursor_after: None,
        }),
    };
    let jobs = JobRunner::new(Arc::new(store), Arc::new(executor), "jobs-test".into(), 60);
    let report = jobs.run_due(10, Utc::now()).await.unwrap();
    assert!(report.idle);
    assert_eq!(report.processed, 0);
}

/// Returns `more`, as an adapter does when it stopped at a per-run bound.
struct ChunkedExecutor;

#[async_trait]
impl SourceExecutor for ChunkedExecutor {
    async fn execute(
        &self,
        _job: &ClaimedJob,
        _cursor_before: Option<&str>,
    ) -> Result<JobOutcome, JobExecError> {
        Ok(JobOutcome {
            evidence_ref: evidence_ref(),
            cursor_after: Some("chunk-1".into()),
            more: true,
            items: 500,
        })
    }
}

/// the next chunk of a
/// large source is read at once, not at the next interval.
#[tokio::test]
async fn a_run_that_asks_for_more_queues_the_next_chunk_at_once() {
    let (pg, store, t, p, s) = setup().await;
    let now = Utc::now();
    store
        .enqueue_slot(t, p, s, now - Duration::minutes(1), 3, now)
        .await
        .unwrap();
    let jobs = JobRunner::new(
        Arc::new(store.clone()),
        Arc::new(ChunkedExecutor),
        "jobs-test".into(),
        60,
    );
    let report = jobs.run_due(1, now).await.unwrap();
    assert_eq!(report.succeeded, 1);
    assert_eq!(
        store.checkpoint(t, p, s).await.unwrap(),
        Some("chunk-1".into())
    );
    let (queued, due_at): (i64, Option<chrono::DateTime<Utc>>) = sqlx::query_as(
        "SELECT COUNT(*), MIN(scheduled_for) FROM collection_jobs
          WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3 AND state='queued'",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(queued, 1, "the next chunk is queued");
    assert!(
        due_at.unwrap() <= Utc::now() + Duration::seconds(5),
        "and due now, not at the next interval"
    );
}

/// Sleeps longer than the lease.
struct SlowExecutor {
    secs: u64,
}

#[async_trait]
impl SourceExecutor for SlowExecutor {
    async fn execute(
        &self,
        _job: &ClaimedJob,
        _cursor_before: Option<&str>,
    ) -> Result<JobOutcome, JobExecError> {
        tokio::time::sleep(std::time::Duration::from_secs(self.secs)).await;
        Ok(JobOutcome {
            evidence_ref: evidence_ref(),
            cursor_after: Some("slow-1".into()),
            more: false,
            items: 1,
        })
    }
}

/// The reported "lease lost or fencing token mismatch": a run longer than
/// its lease could be taken over mid-run. The lease is now renewed while the
/// job runs, so nobody else can claim it and the run commits.
#[tokio::test]
async fn a_run_longer_than_its_lease_keeps_the_lease_and_commits() {
    let (pg, store, t, p, s) = setup().await;
    let now = Utc::now();
    store
        .enqueue_slot(t, p, s, now - Duration::minutes(1), 3, now)
        .await
        .unwrap();
    let jobs = JobRunner::new(
        Arc::new(store.clone()),
        Arc::new(SlowExecutor { secs: 5 }),
        "slow-worker".into(),
        2,
    );
    let run = tokio::spawn(async move { jobs.run_due(1, Utc::now()).await });
    tokio::time::sleep(std::time::Duration::from_millis(3500)).await;
    let rival = PgJobStore::new(pg.pool.clone())
        .claim_next("rival-worker", 60, Utc::now())
        .await
        .unwrap();
    assert!(
        rival.is_none(),
        "a job whose worker is alive must not be claimable by another"
    );
    let report = run.await.unwrap().expect("the pass completes");
    assert_eq!(report.succeeded, 1, "{report:?}");
    assert_eq!(
        store.checkpoint(t, p, s).await.unwrap(),
        Some("slow-1".into())
    );
}

/// Simulates another worker taking the job over mid-run.
struct StolenExecutor {
    pool: sqlx::PgPool,
}

#[async_trait]
impl SourceExecutor for StolenExecutor {
    async fn execute(
        &self,
        job: &ClaimedJob,
        _cursor_before: Option<&str>,
    ) -> Result<JobOutcome, JobExecError> {
        sqlx::query(
            "UPDATE collection_jobs SET fencing_token = fencing_token + 1, lease_owner = 'other'
              WHERE id = $1",
        )
        .bind(job.id)
        .execute(&self.pool)
        .await
        .unwrap();
        Ok(JobOutcome {
            evidence_ref: evidence_ref(),
            cursor_after: Some("stolen".into()),
            more: false,
            items: 1,
        })
    }
}

/// A lost lease belongs to the other worker now: it is reported, and the
/// pass (and `korestra jobs run-once`) carries on instead of exiting with
/// "lease lost or fencing token mismatch".
#[tokio::test]
async fn a_lost_lease_is_reported_and_does_not_abort_the_pass() {
    let (pg, store, t, p, s) = setup().await;
    let now = Utc::now();
    store
        .enqueue_slot(t, p, s, now - Duration::minutes(1), 3, now)
        .await
        .unwrap();
    let jobs = JobRunner::new(
        Arc::new(store.clone()),
        Arc::new(StolenExecutor {
            pool: pg.pool.clone(),
        }),
        "jobs-test".into(),
        60,
    );
    let report = jobs
        .run_due(5, now)
        .await
        .expect("a lost lease must not fail the whole pass");
    assert_eq!(report.lost, 1, "{report:?}");
    assert_eq!(report.succeeded, 0);
    assert_eq!(
        store.checkpoint(t, p, s).await.unwrap(),
        None,
        "the stale worker's cursor is never committed"
    );
}

/// One chunk per source per pass: a large source's next chunk waits for the
/// next pass, so `korestra jobs run-once` and each worker tick
/// return promptly and other sources are not starved behind it.
#[tokio::test]
async fn a_pass_reads_one_chunk_of_a_source_and_leaves_the_next_for_the_next_pass() {
    let (pg, store, t, p, s) = setup().await;
    let now = Utc::now();
    store
        .enqueue_slot(t, p, s, now - Duration::minutes(1), 3, now)
        .await
        .unwrap();
    let jobs = JobRunner::new(
        Arc::new(store.clone()),
        Arc::new(ChunkedExecutor),
        "jobs-test".into(),
        60,
    );
    let report = jobs.run_due(10, now).await.unwrap();
    assert_eq!(report.processed, 1, "{report:?}");
    assert_eq!(report.continued, 1);
    let (queued,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM collection_jobs
          WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3 AND state='queued'",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(queued, 1, "the next chunk waits for the next pass");
    let next = jobs.run_due(10, Utc::now()).await.unwrap();
    assert_eq!(next.processed, 1, "and the next pass reads it: {next:?}");
}
