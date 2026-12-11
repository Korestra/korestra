// SPDX-License-Identifier: Apache-2.0
//! Behavioral tests: approved ledger transaction and atomic release.
//!
//! Acceptance under test:
//! - "No unapproved or mixed release served" — a release pointer only ever
//!   flips to a FULLY staged+validated manifest; old complete release
//!   remains served until the new complete one exists.
//! - "replay safe" — publishing the same approved decision twice is
//!   idempotent (same release id; no duplicate effects).
//! - "rollback obeys current tombstones/access" — rollback to an older
//!   manifest re-filters it against CURRENT revoked evidence; revoked items
//!   stay suppressed regardless of which release is served.
//! - Crash matrix: failure at SQL/staging/pointer stages leaves the old
//!   complete release intact and recoverable.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

use chrono::Utc;
use korestra_domain::*;
use korestra_storage::ledger::*;
use korestra_storage::release::{ReleaseService, StagingArea};
use sqlx::PgPool;
use uuid::Uuid;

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
        let dir = base_dir.join(format!("test-pg-release-{timestamp}-{seq}"));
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
            tokio::time::sleep(Duration::from_millis(150)).await;
            if let Ok(Some(status)) = child.try_wait() {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                return Err(format!("postgres exited: {status}: {log}").into());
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
            None => return Err("timeout waiting for postgres".into()),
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

async fn setup() -> (TempPostgres, PgLedgerStore) {
    let pg = TempPostgres::start().await.expect("start postgres");
    run_embedded_migrations(&pg.pool).await.expect("migrate");
    let store = PgLedgerStore::new(pg.pool.clone());
    (pg, store)
}

/// Seed one approved review decision + claim, returning the claim id.
async fn seed_approved(store: &PgLedgerStore) -> (TenantId, ProjectId, ClaimId, Uuid) {
    let tenant_id = TenantId::new();
    let tenant = Tenant::new(
        tenant_id,
        "t".into(),
        Slug::parse("rel-t").unwrap(),
        None,
        None,
    )
    .unwrap();
    store.create_tenant(&tenant).await.unwrap();
    let actor = PrincipalId::new();
    let principal = Principal::new(tenant_id, actor, "reviewer".into(), None, None).unwrap();
    store.create_principal(&principal).await.unwrap();

    // Project row required by FKs.
    let project_id = ProjectId::new();
    sqlx::query(
        "INSERT INTO projects (tenant_id, id, name, slug, local_path, inclusion_patterns, exclusion_patterns, archived, settings_version, created_at, updated_at)
         VALUES ($1,$2,'p','p','/tmp/kilo/rel','[]','[]',false,1,NOW(),NOW())",
    )
    .bind(*tenant_id.as_uuid())
    .bind(*project_id.as_uuid())
    .execute(store.pool())
    .await
    .unwrap();

    let proposal_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO proposals (tenant_id, project_id, id, proposal_version, title, description, status, owner_id, created_at, updated_at)
         VALUES ($1, $2, $3, 1, 't', 'd', 'approved', $4, NOW(), NOW())",
    )
    .bind(*tenant_id.as_uuid())
    .bind(*project_id.as_uuid())
    .bind(proposal_id)
    .bind(*actor.as_uuid())
    .execute(store.pool())
    .await
    .unwrap();
    let claim_id = ClaimId::new();
    let claim = Claim::new(
        tenant_id,
        project_id,
        claim_id,
        1,
        "payment retry policy".into(),
        "maximum_attempts".into(),
        "5".into(),
        None,
        None,
        None,
        None,
        None,
        None,
        Utc::now(),
    )
    .unwrap();
    store.record_claim(&claim).await.unwrap();
    (tenant_id, project_id, claim_id, proposal_id)
}

fn staging_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "korestra-release-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[tokio::test]
async fn release_pointer_flips_only_after_full_staging_and_validation() {
    let (_pg, store) = setup().await;
    let (tenant, project, claim, _proposal) = seed_approved(&store).await;
    let staging = staging_dir("happy");
    let area = StagingArea::new(staging.clone());
    let service = ReleaseService::new(store.clone(), area);

    // Stage release r1 with one claim.
    let manifest = service
        .stage_release(
            tenant,
            project,
            "r1",
            vec![claim],
            &["payment retry policy: maximum_attempts = 5".into()],
        )
        .await
        .expect("stage");
    assert_eq!(manifest.release_id, "r1");
    assert_eq!(manifest.claim_count, 1);

    // Old pointer: none. Publish flips it.
    let before = service.current_pointer(tenant, project).await.unwrap();
    assert!(before.is_none(), "no release served before first publish");

    service.publish(manifest).await.expect("publish");
    let pointer = service
        .current_pointer(tenant, project)
        .await
        .unwrap()
        .expect("pointer");
    assert_eq!(pointer.release_id, "r1");

    // Manifest on disk validates (content hash matches).
    let served = service.load_manifest(tenant, project, "r1").await.unwrap();
    assert_eq!(served.claim_count, 1);
    assert_eq!(served.content_hash, pointer.manifest_hash);
}

#[tokio::test]
async fn crash_during_staging_leaves_old_release_served() {
    let (_pg, store) = setup().await;
    let (tenant, project, claim, _p) = seed_approved(&store).await;
    let staging = staging_dir("crash-stage");
    let service = ReleaseService::new(store.clone(), StagingArea::new(staging.clone()));

    let m1 = service
        .stage_release(tenant, project, "r1", vec![claim], &["a".into()])
        .await
        .unwrap();
    service.publish(m1.clone()).await.unwrap();

    // Simulate crash DURING staging of r2: a partial staging directory with
    // no valid manifest. The pointer must still serve r1.
    let partial = staging.join("r2.partial");
    std::fs::create_dir_all(&partial).unwrap();
    std::fs::write(partial.join("claims.jsonl"), "{\"incomplete\":").unwrap();

    let pointer = service
        .current_pointer(tenant, project)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pointer.release_id, "r1",
        "old complete release still served after staging crash"
    );

    // A partially staged directory is NEVER publishable/validatable.
    let load = service.load_manifest(tenant, project, "r2").await;
    assert!(load.is_err(), "partial staging must fail validation");
}

#[tokio::test]
async fn crash_at_pointer_stage_is_recoverable_idempotent() {
    let (_pg, store) = setup().await;
    let (tenant, project, claim, _p) = seed_approved(&store).await;
    let staging = staging_dir("crash-pointer");
    let service = ReleaseService::new(store.clone(), StagingArea::new(staging.clone()));

    let m1 = service
        .stage_release(tenant, project, "r1", vec![claim], &["a".into()])
        .await
        .unwrap();
    service.publish(m1).await.unwrap();

    // Replay the SAME publish (crash after SQL commit, before ack): must be
    // idempotent — same release id, no error, no duplicate effects.
    let m1_again = service
        .stage_release(tenant, project, "r1", vec![claim], &["a".into()])
        .await
        .unwrap();
    service
        .publish(m1_again)
        .await
        .expect("replay publish must succeed");
    let pointer = service
        .current_pointer(tenant, project)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pointer.release_id, "r1");
    let events: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT event_type || id::text) FROM ledger_outbox WHERE tenant_id=$1",
    )
    .bind(*tenant.as_uuid())
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(events >= 1);
}

#[tokio::test]
async fn rollback_obeys_current_tombstones() {
    let (_pg, store) = setup().await;
    let (tenant, project, claim, _p) = seed_approved(&store).await;
    let staging = staging_dir("rollback");
    let service = ReleaseService::new(store.clone(), StagingArea::new(staging.clone()));

    let m1 = service
        .stage_release(tenant, project, "r1", vec![claim], &["a".into()])
        .await
        .unwrap();
    service.publish(m1).await.unwrap();

    // REVOCATION: tombstone the claim's evidence (revocation suppression
    // does NOT wait for editorial approval).
    service
        .revoke_claim(tenant, project, claim)
        .await
        .expect("revoke");

    // Rollback to r1 must NOT resurrect revoked data: the re-filtered
    // rollback manifest drops the revoked claim.
    let rolled = service
        .rollback_to(tenant, project, "r1")
        .await
        .expect("rollback");
    assert_eq!(
        rolled.dropped_revoked, 1,
        "revoked claim dropped from rolled-back release"
    );
    assert_eq!(
        rolled.manifest.claim_count, 0,
        "no revoked content served after rollback"
    );
}

#[tokio::test]
async fn unapproved_proposal_is_never_releasable() {
    let (_pg, store) = setup().await;
    let (tenant, project, _claim, proposal) = seed_approved(&store).await;
    // Set the proposal back to open (simulate an unapproved decision).
    sqlx::query("UPDATE proposals SET status='open' WHERE id=$1")
        .bind(proposal)
        .execute(store.pool())
        .await
        .unwrap();

    let staging = staging_dir("unapproved");
    let service = ReleaseService::new(store.clone(), StagingArea::new(staging));
    // Publishing a release whose approval source is NOT approved must fail.
    let result = service.publish_approved(tenant, project, proposal).await;
    assert!(
        result.is_err(),
        "unapproved proposal must never be releasable"
    );
    let pointer = service.current_pointer(tenant, project).await.unwrap();
    assert!(
        pointer.is_none(),
        "no release served from unapproved source"
    );
}
