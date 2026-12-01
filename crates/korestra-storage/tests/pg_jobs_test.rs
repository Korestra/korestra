// SPDX-License-Identifier: Apache-2.0
//! Durable jobs/recovery tests against real PostgreSQL 18.
//!
//! Covered: idempotent enqueue + no duplicate active run; cursor advance
//! requires evidence; crash-before-checkpoint reclaim with fencing; stale
//! worker rejection; per-source partial success; backoff and dead-letter.

use chrono::{Duration, Utc};
use korestra_domain::*;
use korestra_storage::jobs::*;
use korestra_storage::ledger::*;
use korestra_storage::*;
use sqlx::PgPool;
use std::path::PathBuf;
use std::process::{Child, Command};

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
        // Ask the OS for a free port rather than deriving one from the pid:
        // `BASE + (pid % 100) * 10` collides whenever two concurrent test
        // binaries have pids differing by a multiple of 100.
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

async fn seed(pool: &PgPool) -> (TenantId, ProjectId, SourceId, SourceId) {
    let store = PgLedgerStore::new(pool.clone());
    let proj_store = PgProjectStore::new(pool.clone());
    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Jobs Tenant".into(),
                Slug::parse(&format!("jb-{}", &tenant_id.to_string()[..8])).unwrap(),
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
        Slug::parse(&format!("jbp-{}", &ProjectId::new().to_string()[..8])).unwrap(),
        "/srv/jobs",
        vec![],
        vec![],
    )
    .unwrap();
    proj_store.create_project(&project).await.unwrap();
    let mut source_ids = Vec::new();
    for name in ["source-a", "source-b"] {
        let id = SourceId::new();
        store
            .create_source(
                &Source::new(
                    tenant_id,
                    project.id,
                    id,
                    "github".into(),
                    name.into(),
                    "".into(),
                    None,
                    serde_json::json!({}),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        source_ids.push(id);
    }
    (tenant_id, project.id, source_ids[0], source_ids[1])
}

async fn setup() -> (
    TempPostgres,
    PgJobStore,
    TenantId,
    ProjectId,
    SourceId,
    SourceId,
) {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("migrations");
    let (t, p, s1, s2) = seed(&pg.pool).await;
    let store = PgJobStore::new(pg.pool.clone());
    (pg, store, t, p, s1, s2)
}

#[tokio::test]
async fn enqueue_is_idempotent_and_prevents_duplicate_active_run() {
    let (_pg, store, t, p, s1, _s2) = setup().await;
    let now = Utc::now();
    let slot = now - Duration::minutes(1);

    let first = store.enqueue_slot(t, p, s1, slot, 3, now).await.unwrap();
    assert!(first.is_some(), "first enqueue creates a job");
    // Same slot again: idempotent (no duplicate).
    let again = store.enqueue_slot(t, p, s1, slot, 3, now).await.unwrap();
    assert!(again.is_none(), "same slot is idempotent");
    // A different slot while a job is still active: blocked (no duplicate active run).
    let other_slot = now - Duration::minutes(2);
    let blocked = store
        .enqueue_slot(t, p, s1, other_slot, 3, now)
        .await
        .unwrap();
    assert!(
        blocked.is_none(),
        "only one active run per source is allowed"
    );
}

#[tokio::test]
async fn cursor_advance_requires_evidence() {
    let (_pg, store, t, p, s1, _s2) = setup().await;
    let now = Utc::now();
    store
        .enqueue_slot(t, p, s1, now - Duration::minutes(1), 3, now)
        .await
        .unwrap();
    let job = store
        .claim_next("worker-1", 60, now)
        .await
        .unwrap()
        .unwrap();

    // Completing with an empty evidence ref must fail and must not advance the cursor.
    let err = store
        .complete(
            &job,
            "worker-1",
            job.fencing_token,
            Some("cursor-1"),
            "",
            now,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, JobError::MissingEvidence));
    assert_eq!(store.checkpoint(t, p, s1).await.unwrap(), None);
}

#[tokio::test]
async fn complete_advances_checkpoint_with_evidence() {
    let (_pg, store, t, p, s1, _s2) = setup().await;
    let now = Utc::now();
    store
        .enqueue_slot(t, p, s1, now - Duration::minutes(1), 3, now)
        .await
        .unwrap();
    let job = store
        .claim_next("worker-1", 60, now)
        .await
        .unwrap()
        .unwrap();
    store
        .complete(
            &job,
            "worker-1",
            job.fencing_token,
            Some("cursor-1"),
            &format!("{}-obj://sha256/abc", korestra_domain::stored::label()),
            now,
        )
        .await
        .unwrap();

    let status = store.status(&job).await.unwrap();
    assert_eq!(status.state, "succeeded");
    assert_eq!(status.cursor_after.as_deref(), Some("cursor-1"));
    assert_eq!(
        status.evidence_ref,
        Some(format!(
            "{}-obj://sha256/abc",
            korestra_domain::stored::label()
        ))
    );
    assert_eq!(
        store.checkpoint(t, p, s1).await.unwrap().as_deref(),
        Some("cursor-1")
    );
}

#[tokio::test]
async fn crash_before_checkpoint_is_reclaimable_and_stale_worker_is_fenced() {
    let (_pg, store, t, p, s1, _s2) = setup().await;
    let now = Utc::now();
    store
        .enqueue_slot(t, p, s1, now - Duration::minutes(1), 3, now)
        .await
        .unwrap();

    // Worker 1 claims, then "crashes" (never completes) with a short lease.
    let crashed = store.claim_next("worker-1", 1, now).await.unwrap().unwrap();
    assert_eq!(store.checkpoint(t, p, s1).await.unwrap(), None);

    // After the lease expires, another worker reclaims the same job.
    let later = now + Duration::seconds(5);
    let recovered = store
        .claim_next("worker-2", 60, later)
        .await
        .unwrap()
        .expect("expired lease is reclaimable");
    assert_eq!(recovered.id, crashed.id);
    assert!(
        recovered.fencing_token > crashed.fencing_token,
        "fencing token increments"
    );

    // The stale worker can no longer complete the job.
    let stale = store
        .complete(
            &crashed,
            "worker-1",
            crashed.fencing_token,
            Some("c"),
            "evidence",
            later,
        )
        .await
        .unwrap_err();
    assert!(matches!(stale, JobError::LeaseLost(_)));

    // The new owner can complete, and only then does the cursor advance.
    store
        .complete(
            &recovered,
            "worker-2",
            recovered.fencing_token,
            Some("cursor-2"),
            "evidence",
            later,
        )
        .await
        .unwrap();
    assert_eq!(
        store.checkpoint(t, p, s1).await.unwrap().as_deref(),
        Some("cursor-2")
    );
}

#[tokio::test]
async fn partial_source_success_is_retained() {
    let (_pg, store, t, p, s1, s2) = setup().await;
    let now = Utc::now();
    for source in [s1, s2] {
        store
            .enqueue_slot(t, p, source, now - Duration::minutes(1), 3, now)
            .await
            .unwrap();
    }
    let a = store
        .claim_next("worker-1", 60, now)
        .await
        .unwrap()
        .unwrap();
    let b = store
        .claim_next("worker-1", 60, now)
        .await
        .unwrap()
        .unwrap();
    assert!(a.id != b.id);

    // Source A succeeds: its checkpoint advances.
    store
        .complete(
            &a,
            "worker-1",
            a.fencing_token,
            Some("cursor-a"),
            "evidence-a",
            now,
        )
        .await
        .unwrap();
    // Source B fails: its checkpoint is untouched and it becomes retryable.
    let retry_at = now + Duration::seconds(30);
    let state = store
        .fail(
            &b,
            "worker-1",
            b.fencing_token,
            "429 rate limited",
            Some(retry_at),
            now,
        )
        .await
        .unwrap();
    assert_eq!(state, "queued");

    let (ok_source, retry_source) = if a.source_id == s1 {
        (s1, s2)
    } else {
        (s2, s1)
    };
    assert_eq!(
        store.checkpoint(t, p, ok_source).await.unwrap().as_deref(),
        Some("cursor-a"),
        "successful source keeps its advanced cursor"
    );
    assert_eq!(
        store.checkpoint(t, p, retry_source).await.unwrap(),
        None,
        "failed source does not advance"
    );
}

#[tokio::test]
async fn backoff_defers_retry_and_eventually_dead_letters() {
    let (_pg, store, t, p, s1, _s2) = setup().await;
    let now = Utc::now();
    store
        .enqueue_slot(t, p, s1, now - Duration::minutes(1), 2, now)
        .await
        .unwrap();

    let job = store.claim_next("w", 60, now).await.unwrap().unwrap();
    let retry_at = now + Duration::seconds(60);
    store
        .fail(&job, "w", job.fencing_token, "429", Some(retry_at), now)
        .await
        .unwrap();

    // Backoff: not claimable before retry_at...
    assert!(store
        .claim_next("w", 60, now + Duration::seconds(30))
        .await
        .unwrap()
        .is_none());
    // ...claimable after.
    let retried = store
        .claim_next("w", 60, now + Duration::seconds(61))
        .await
        .unwrap()
        .expect("claimable after backoff");

    // Second failure reaches max_attempts -> dead letter.
    let state = store
        .fail(
            &retried,
            "w",
            retried.fencing_token,
            "429 again",
            None,
            now + Duration::seconds(62),
        )
        .await
        .unwrap();
    assert_eq!(state, "dead");
    let status = store.status(&retried).await.unwrap();
    assert_eq!(status.state, "dead");
    assert_eq!(status.attempt, 2);
    // No cursor was ever advanced by a failure.
    assert_eq!(store.checkpoint(t, p, s1).await.unwrap(), None);
}
