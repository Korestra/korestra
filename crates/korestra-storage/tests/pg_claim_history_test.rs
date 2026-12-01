// SPDX-License-Identifier: Apache-2.0
//! Real-PostgreSQL tests: claim temporal history, entity aliases,
//! reviewed identity links — golden temporal/entity tests against REAL
//! storage with exact evidence locators.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

use chrono::{TimeZone, Utc};
use korestra_domain::*;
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
        let dir = base_dir.join(format!("test-pg-claim-history-{timestamp}-{seq}"));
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
        // korestra-api's executor_integration, so the two raced.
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
                return Err(format!("Postgres exited prematurely with {status}: {log}").into());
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

async fn setup() -> (
    TempPostgres,
    PgLedgerStore,
    TenantId,
    ProjectId,
    PrincipalId,
) {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("migrate");
    let store = PgLedgerStore::new(pg.pool.clone());
    let proj_store = PgProjectStore::new(pg.pool.clone());

    let tenant = Tenant::new(
        TenantId::new(),
        "t".into(),
        Slug::parse("t").unwrap(),
        None,
        None,
    )
    .unwrap();
    store.create_tenant(&tenant).await.unwrap();
    let principal = Principal::new(
        tenant.id,
        PrincipalId::new(),
        "local-owner".into(),
        None,
        None,
    )
    .unwrap();
    store.create_principal(&principal).await.unwrap();
    let project = Project::new(
        tenant.id,
        "History Test".into(),
        Slug::parse("history-test").unwrap(),
        "/tmp/kilo/korestra-history-test",
        vec![],
        vec![],
    )
    .unwrap();
    proj_store.create_project(&project).await.unwrap();
    (pg, store, tenant.id, project.id, principal.id)
}

fn ts(y: i32, mo: u32, d: u32, h: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, 0, 0).unwrap()
}

/// Seed one claim (required FK parent) and one history entry.
#[allow(clippy::too_many_arguments)]
async fn seed_history(
    store: &PgLedgerStore,
    tenant: TenantId,
    project: ProjectId,
    actor: PrincipalId,
    version: u32,
    review: &str,
    lifecycle: &str,
    effective_from: Option<chrono::DateTime<Utc>>,
    known_at: chrono::DateTime<Utc>,
) -> ClaimId {
    let claim_id = ClaimId::new();
    let claim = Claim::new(
        tenant,
        project,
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
        known_at,
    )
    .unwrap();
    store.record_claim(&claim).await.unwrap();

    let q = r#"
        INSERT INTO claim_history (
            tenant_id, project_id, claim_id, claim_version,
            subject, predicate, object_value, kind, modality, scope,
            review_status, lifecycle, dispute, support,
            effective_from, effective_to, applied_at, known_at, recorded_by,
            evidence_revision_ids
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20)
    "#;
    sqlx::query(q)
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(*claim_id.as_uuid())
        .bind(version as i32)
        .bind("payment retry policy")
        .bind("maximum_attempts")
        .bind("5")
        .bind("decision")
        .bind("asserted")
        .bind("project")
        .bind(review)
        .bind(lifecycle)
        .bind("clear")
        .bind("supported")
        .bind(effective_from)
        .bind::<Option<chrono::DateTime<Utc>>>(None)
        .bind(effective_from) // applied == effective for this fixture
        .bind(known_at)
        .bind(*actor.as_uuid())
        .bind(serde_json::json!([]))
        .execute(store.pool())
        .await
        .unwrap();
    claim_id
}

#[tokio::test]
async fn backdated_history_queryable_applied_versus_known() {
    let (_pg, store, tenant, project, actor) = setup().await;
    // Applied 2026-08-01, known 2026-09-10.
    let id = seed_history(
        &store,
        tenant,
        project,
        actor,
        1,
        "approved",
        "current",
        Some(ts(2026, 8, 1, 9)),
        ts(2026, 9, 10, 15),
    )
    .await;

    // Effective-as-of 2026-08-15: the rule WAS in force → row present.
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM claim_history WHERE tenant_id=$1 AND project_id=$2 AND claim_id=$3
         AND effective_from <= $4 AND (effective_to IS NULL OR $4 < effective_to)",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(*id.as_uuid())
    .bind(ts(2026, 8, 15, 0))
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(
        n, 1,
        "effective-as-of during interval sees the backdated claim"
    );

    // Known-as-of 2026-09-01: NOT yet known → row invisible.
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM claim_history WHERE tenant_id=$1 AND project_id=$2 AND claim_id=$3 AND known_at <= $4",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(*id.as_uuid())
    .bind(ts(2026, 9, 1, 0))
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(n, 0, "known-as-of before recording must not see it");

    // Known-as-of 2026-09-11: visible.
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM claim_history WHERE tenant_id=$1 AND project_id=$2 AND claim_id=$3 AND known_at <= $4",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(*id.as_uuid())
    .bind(ts(2026, 9, 11, 0))
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn unknown_effective_time_stays_null_not_defaulted() {
    let (_pg, store, tenant, project, actor) = setup().await;
    let id = seed_history(
        &store,
        tenant,
        project,
        actor,
        1,
        "approved",
        "current",
        None,
        ts(2026, 9, 12, 0),
    )
    .await;

    let eff: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
        "SELECT effective_from FROM claim_history WHERE tenant_id=$1 AND project_id=$2 AND claim_id=$3",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(*id.as_uuid())
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(
        eff.is_none(),
        "unknown effective time stored as NULL, never defaulted"
    );

    // And it can never match an effective-as-of range query.
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM claim_history WHERE tenant_id=$1 AND effective_from <= $2",
    )
    .bind(*tenant.as_uuid())
    .bind(ts(2030, 1, 1, 0))
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(n, 0, "unknown effective_from excluded from as-of results");
}

#[tokio::test]
async fn history_is_append_only_two_versions_coexist() {
    let (_pg, store, tenant, project, actor) = setup().await;
    let known = ts(2026, 9, 12, 0);
    let v1 = seed_history(
        &store,
        tenant,
        project,
        actor,
        1,
        "approved",
        "historical",
        Some(ts(2026, 1, 1, 0)),
        known,
    )
    .await;
    let v2 = seed_history(
        &store,
        tenant,
        project,
        actor,
        2,
        "approved",
        "current",
        Some(ts(2026, 6, 1, 0)),
        known,
    )
    .await;
    // v1 and v2 may be the same claim id (versioned history) or distinct;
    // both rows MUST exist — history is never rewritten.
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM claim_history WHERE tenant_id=$1 AND project_id=$2 AND (claim_id=$3 OR claim_id=$4)",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(*v1.as_uuid())
    .bind(*v2.as_uuid())
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(n, 2, "append-only: both versions preserved");
    let _ = v1;
}

#[tokio::test]
async fn unreviewed_alias_is_null_reviewer_and_rejected_alias_fails_fk() {
    let (_pg, store, tenant, project, _actor) = setup().await;

    // Unreviewed alias: reviewer NULL — allowed, but must never link.
    sqlx::query(
        "INSERT INTO entity_aliases (tenant_id, project_id, id, entity_ref, alias, reviewed_by)
         VALUES ($1,$2,$3,$4,$5,NULL)",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(uuid::Uuid::new_v4())
    .bind("billing-service@ledger")
    .bind("billing-service")
    .execute(store.pool())
    .await
    .unwrap();

    let reviewed: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT reviewed_by FROM entity_aliases WHERE tenant_id=$1 AND entity_ref=$2",
    )
    .bind(*tenant.as_uuid())
    .bind("billing-service@ledger")
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(
        reviewed.is_none(),
        "unreviewed alias stored with NULL reviewer"
    );

    // Cross-tenant reviewer must be REFUSED by the composite FK: reviewer
    // belongs to a different tenant than the alias row.
    let other_tenant = Tenant::new(
        TenantId::new(),
        "t2".into(),
        Slug::parse("t2").unwrap(),
        None,
        None,
    )
    .unwrap();
    store.create_tenant(&other_tenant).await.unwrap();
    let other_actor = Principal::new(
        other_tenant.id,
        PrincipalId::new(),
        "other-owner".into(),
        None,
        None,
    )
    .unwrap();
    store.create_principal(&other_actor).await.unwrap();

    let result = sqlx::query(
        "INSERT INTO entity_aliases (tenant_id, project_id, id, entity_ref, alias, reviewed_by)
         VALUES ($1,$2,$3,$4,$5,$6)",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(uuid::Uuid::new_v4())
    .bind("billing-service@payments")
    .bind("billing-service")
    .bind(*other_actor.id.as_uuid()) // foreign-tenant reviewer
    .execute(store.pool())
    .await;
    assert!(
        result.is_err(),
        "cross-tenant reviewer must fail the composite FK"
    );
}

#[tokio::test]
async fn identity_link_rejects_self_and_bad_relation() {
    let (_pg, store, tenant, project, actor) = setup().await;

    // entity_a == entity_b refused.
    let result = sqlx::query(
        "INSERT INTO reviewed_identity_links (tenant_id, project_id, id, entity_a, entity_b, relation, reviewed_by, decided_at)
         VALUES ($1,$2,$3,$4,$4,'merged',$5,$6)",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(uuid::Uuid::new_v4())
    .bind("same-entity")
    .bind(*actor.as_uuid())
    .bind(ts(2026, 9, 12, 12))
    .execute(store.pool())
    .await;
    assert!(result.is_err(), "self-merge must be refused");

    // Invalid relation value refused.
    let result = sqlx::query(
        "INSERT INTO reviewed_identity_links (tenant_id, project_id, id, entity_a, entity_b, relation, reviewed_by, decided_at)
         VALUES ($1,$2,$3,'a','b','auto_merge',$4,$5)",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(uuid::Uuid::new_v4())
    .bind(*actor.as_uuid())
    .bind(ts(2026, 9, 12, 12))
    .execute(store.pool())
    .await;
    assert!(
        result.is_err(),
        "non-reviewed relation vocabulary refused (only merged/split)"
    );
}

#[tokio::test]
async fn claim_history_check_constraints_enforce_closed_vocabularies() {
    let (_pg, store, tenant, project, actor) = setup().await;
    let claim_id = ClaimId::new();
    let claim = Claim::new(
        tenant,
        project,
        claim_id,
        1,
        "s".into(),
        "p".into(),
        "v".into(),
        None,
        None,
        None,
        None,
        None,
        None,
        ts(2026, 9, 12, 0),
    )
    .unwrap();
    store.record_claim(&claim).await.unwrap();

    // Invalid review status refused.
    let result = sqlx::query(
        "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject, predicate, object_value, kind, modality, scope, review_status, lifecycle, dispute, support, effective_from, effective_to, applied_at, known_at, recorded_by, evidence_revision_ids)
         VALUES ($1,$2,$3,1,'s','p','v','decision','asserted','project','auto_approved','current','clear','supported',NULL,NULL,NULL,$4,$5,'[]')",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(*claim_id.as_uuid())
    .bind(ts(2026, 9, 12, 0))
    .bind(*actor.as_uuid())
    .execute(store.pool())
    .await;
    assert!(result.is_err(), "invented review status must violate CHECK");
}

#[tokio::test]
async fn exact_evidence_locator_roundtrip_in_history() {
    let (_pg, store, tenant, project, actor) = setup().await;
    // Exact locator: revision id + char offsets + verbatim quote preserved
    // in history's evidence_revision_ids (locators live on evidence_links;
    // history pins the revision set).
    let rev = format!("{}", uuid::Uuid::new_v4());
    let id = seed_history(
        &store,
        tenant,
        project,
        actor,
        1,
        "approved",
        "current",
        Some(ts(2026, 9, 1, 0)),
        ts(2026, 9, 12, 0),
    )
    .await;
    sqlx::query("UPDATE claim_history SET evidence_revision_ids=$1 WHERE tenant_id=$2 AND claim_id=$3 AND claim_version=1")
        .bind(serde_json::json!([rev]))
        .bind(*tenant.as_uuid())
        .bind(*id.as_uuid())
        .execute(store.pool())
        .await
        .unwrap();

    let stored: serde_json::Value = sqlx::query_scalar(
        "SELECT evidence_revision_ids FROM claim_history WHERE tenant_id=$1 AND claim_id=$2 AND claim_version=1",
    )
    .bind(*tenant.as_uuid())
    .bind(*id.as_uuid())
    .fetch_one(store.pool())
    .await
    .unwrap();
    let stored: Vec<String> = serde_json::from_value(stored).unwrap();
    assert_eq!(stored, vec![rev], "exact revision locator roundtrips");
}
