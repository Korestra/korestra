// SPDX-License-Identifier: Apache-2.0
//! Remediation R2b/R3 integration: the connector-backed executor against
//! real PostgreSQL 18 and a real content-addressed evidence store.
//!
//! A deterministic connector stands in at the SOURCE boundary only. The
//! executor, ledger transactions, blob-before-row evidence protocol and cursor
//! semantics under test are the real production paths.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use korestra_api::executor::{CollectionExecutor, ConnectorFactory};
use korestra_connectors::fixture::{Faults, FixtureConnector};
use korestra_connectors::SourceConnector;
use korestra_domain::{ProjectId, SourceId, TenantId};
use korestra_storage::job_driver::{JobExecError, SourceExecutor};
use korestra_storage::jobs::{ClaimedJob, PgJobStore};
use korestra_storage::ledger::{apply_migrations, PgLedgerStore};
use korestra_storage::projects::PgProjectStore;
use korestra_storage::EvidenceStore;

struct TempPostgres {
    dir: PathBuf,
    child: Child,
    pub pool: sqlx::PgPool,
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
        let dir = base_dir.join(format!("test-pg-exec-{timestamp}-{seq}"));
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
        // This suite's old base (56000) was identical to
        // pg_claim_history_test's, so the two raced under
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
            if let Ok(p) = sqlx::PgPool::connect(&url).await {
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

fn tmp_evidence(tag: &str) -> (PathBuf, Arc<EvidenceStore>) {
    let dir = std::env::temp_dir().join(format!(
        "korestra-exec-evidence-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    (dir.clone(), Arc::new(EvidenceStore::open(&dir).unwrap()))
}

async fn seed(pool: &sqlx::PgPool, provider: &str) -> (TenantId, ProjectId, SourceId) {
    use korestra_domain::*;
    let store = PgLedgerStore::new(pool.clone());
    let proj_store = PgProjectStore::new(pool.clone());
    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Exec Tenant".into(),
                Slug::parse(&format!("ex-{}", &tenant_id.to_string()[..8])).unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let project = Project::new(
        tenant_id,
        "Exec Project".into(),
        Slug::parse(&format!("exp-{}", &ProjectId::new().to_string()[..8])).unwrap(),
        "/srv/exec",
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
                provider.into(),
                "exec-source".into(),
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

struct FixtureFactory {
    faults: Faults,
    tenant: std::sync::Mutex<Option<TenantId>>,
}

#[async_trait]
impl ConnectorFactory for FixtureFactory {
    async fn build(
        &self,
        tenant_id: TenantId,
        _provider: &str,
        _account: &str,
        _config: &serde_json::Value,
    ) -> Result<Box<dyn SourceConnector>, JobExecError> {
        let mut c = FixtureConnector::new(self.faults);
        c.tenant = *tenant_id.as_uuid();
        *self.tenant.lock().unwrap() = Some(tenant_id);
        Ok(Box::new(c))
    }
}

fn claimed(t: TenantId, p: ProjectId, s: SourceId) -> ClaimedJob {
    ClaimedJob {
        tenant_id: t,
        project_id: p,
        source_id: s,
        id: uuid::Uuid::new_v4(),
        fencing_token: 1,
        attempt: 0,
        cursor_before: None,
        scheduled_for: Utc::now(),
        max_attempts: 3,
    }
}

#[tokio::test]
async fn executor_persists_revisions_with_evidence_and_returns_a_cursor() {
    let pg = TempPostgres::start().await.unwrap();
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let (t, p, s) = seed(&pg.pool, "fixture").await;
    let (_dir, evidence) = tmp_evidence("success");

    let factory = Arc::new(FixtureFactory {
        faults: Faults::default(),
        tenant: std::sync::Mutex::new(None),
    });
    let executor = CollectionExecutor::new(pg.pool.clone(), evidence.clone(), factory);
    let outcome = executor
        .execute(&claimed(t, p, s), None)
        .await
        .expect("bootstrap observation must succeed");

    assert!(!outcome.evidence_ref.is_empty());
    assert!(
        outcome.cursor_after.is_some(),
        "a resumable cursor is produced"
    );

    // Revisions persisted, each backed by an exact evidence object.
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT item_ref, object_ref FROM source_revisions WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .fetch_all(&pg.pool)
    .await
    .unwrap();
    assert!(!rows.is_empty(), "observations must be persisted");
    for (_item, obj) in rows {
        let obj = obj.expect("every revision carries an object_ref");
        assert!(evidence.get_by_str(&obj).is_ok(), "evidence bytes resolve");
    }

    // The run is recorded: when it started, and that it succeeded, so the
    // next run knows what "since the last run" means.
    let (status, started, success): (
        String,
        chrono::DateTime<chrono::Utc>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT last_status, last_started_at, last_success_started_at FROM agent_checkpoints
          WHERE tenant_id=$1 AND project_id=$2 AND agent='collect' AND scope=$3",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(s.as_uuid().to_string())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(status, "succeeded");
    assert_eq!(success, Some(started));
}

#[tokio::test]
async fn executor_expired_cursor_is_terminal_and_blocks_any_cursor_advance() {
    let pg = TempPostgres::start().await.unwrap();
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let (t, p, s) = seed(&pg.pool, "fixture").await;
    let (_dir, evidence) = tmp_evidence("expired");

    let factory = Arc::new(FixtureFactory {
        faults: Faults {
            cursor_expired: true,
            ..Default::default()
        },
        tenant: std::sync::Mutex::new(None),
    });
    let executor = CollectionExecutor::new(pg.pool.clone(), evidence, factory);
    let err = executor
        .execute(&claimed(t, p, s), Some("stale-cursor"))
        .await
        .expect_err("an expired cursor must not be reported as success");
    assert!(matches!(err, JobExecError::CursorUnavailable(_)));

    // No revision may be persisted from an unusable delta view.
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM source_revisions WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(count, 0, "an expired cursor is not a silent re-bootstrap");

    // A failed run is recorded as failed and moves no checkpoint.
    let (status, success): (String, Option<chrono::DateTime<chrono::Utc>>) = sqlx::query_as(
        "SELECT last_status, last_success_started_at FROM agent_checkpoints
          WHERE tenant_id=$1 AND project_id=$2 AND agent='collect' AND scope=$3",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(s.as_uuid().to_string())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert!(status.starts_with("failed"), "{status}");
    assert_eq!(success, None);
}

#[tokio::test]
async fn executor_rejects_a_foreign_cursor_as_terminal() {
    // A stored cursor the adapter cannot decode must NOT retry forever: it is
    // terminal (explicit re-bootstrap required), identical to cursor expiry.
    let pg = TempPostgres::start().await.unwrap();
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let (t, p, s) = seed(&pg.pool, "fixture").await;
    let (_dir, evidence) = tmp_evidence("foreign-cursor");

    let factory = Arc::new(FixtureFactory {
        faults: Faults::default(),
        tenant: std::sync::Mutex::new(None),
    });
    let executor = CollectionExecutor::new(pg.pool.clone(), evidence, factory);
    // The fixture only accepts "page-1"/"page-2"; this foreign token is invalid.
    let err = executor
        .execute(&claimed(t, p, s), Some("bootstrap:github:123"))
        .await
        .expect_err("a foreign cursor must fail, not silently re-bootstrap");
    assert!(
        matches!(err, JobExecError::CursorUnavailable(_)),
        "invalid cursors must be terminal, got {err:?}"
    );
}

#[tokio::test]
async fn executor_bootstrap_without_a_cursor_is_not_treated_as_no_changes() {
    let pg = TempPostgres::start().await.unwrap();
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let (t, p, s) = seed(&pg.pool, "fixture").await;
    let (_dir, evidence) = tmp_evidence("bootstrap");

    let factory = Arc::new(FixtureFactory {
        faults: Faults::default(),
        tenant: std::sync::Mutex::new(None),
    });
    let executor = CollectionExecutor::new(pg.pool.clone(), evidence, factory);
    let outcome = executor.execute(&claimed(t, p, s), None).await.unwrap();
    assert!(outcome.cursor_after.is_some());

    // The driver then commits it and the checkpoint advances.
    let job_store = PgJobStore::new(pg.pool.clone());
    let job = claimed(t, p, s);
    // Simulate the driver's successful commit (evidence present, cursor present).
    sqlx::query(
        "INSERT INTO collection_jobs (tenant_id, project_id, source_id, id, scheduled_for, state, attempt, max_attempts, lease_owner, lease_expires_at, fencing_token, created_at, updated_at)
         VALUES ($1,$2,$3,$4,$5,'running',0,3,'test',$6,1,$5,$5)",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .bind(job.id)
    .bind(Utc::now())
    .bind(Utc::now() + chrono::Duration::minutes(5))
    .execute(&pg.pool)
    .await
    .unwrap();
    job_store
        .complete(
            &job,
            "test",
            1,
            outcome.cursor_after.as_deref(),
            &outcome.evidence_ref,
            Utc::now(),
        )
        .await
        .unwrap();
    assert!(job_store.checkpoint(t, p, s).await.unwrap().is_some());
}

async fn revision_count(pool: &sqlx::PgPool, t: TenantId, p: ProjectId, s: SourceId) -> i64 {
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM source_revisions WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .fetch_one(pool)
    .await
    .unwrap();
    count
}

/// a run that stops at a
/// per-run bound is a SUCCESS that keeps what it read and asks for the next
/// chunk — before this, "issue cap 500 reached" discarded the run and a large
/// project never collected.
#[tokio::test]
async fn a_run_stopped_at_a_bound_keeps_what_it_read_and_asks_for_more() {
    let pg = TempPostgres::start().await.unwrap();
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let (t, p, s) = seed(&pg.pool, "fixture").await;
    let (_dir, evidence) = tmp_evidence("deferred");
    let factory = Arc::new(FixtureFactory {
        faults: Faults {
            deferred: true,
            ..Default::default()
        },
        tenant: std::sync::Mutex::new(None),
    });
    let executor = CollectionExecutor::new(pg.pool.clone(), evidence, factory);
    let outcome = executor
        .execute(&claimed(t, p, s), None)
        .await
        .expect("a bounded chunk is a successful run, not a failure");
    assert!(
        outcome.more,
        "the driver must be told to read the next chunk"
    );
    assert!(
        outcome.cursor_after.is_some(),
        "the cursor records where to continue"
    );
    assert_eq!(outcome.items, 2);
    assert_eq!(revision_count(&pg.pool, t, p, s).await, 2);
}

/// A listing that is genuinely incomplete (a denied page) still retries and
/// still moves no cursor — but what WAS observed is kept, so a large source
/// is never left with nothing.
#[tokio::test]
async fn an_incomplete_listing_keeps_the_items_it_did_observe() {
    let pg = TempPostgres::start().await.unwrap();
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let (t, p, s) = seed(&pg.pool, "fixture").await;
    let (_dir, evidence) = tmp_evidence("incomplete-keeps");
    let factory = Arc::new(FixtureFactory {
        faults: Faults {
            listing_incomplete: true,
            ..Default::default()
        },
        tenant: std::sync::Mutex::new(None),
    });
    let executor = CollectionExecutor::new(pg.pool.clone(), evidence, factory);
    let err = executor
        .execute(&claimed(t, p, s), None)
        .await
        .expect_err("an incomplete listing is retried");
    assert!(matches!(err, JobExecError::Transient(_)), "{err:?}");
    assert_eq!(
        revision_count(&pg.pool, t, p, s).await,
        1,
        "the observed item is a real observation and must be kept"
    );
}
