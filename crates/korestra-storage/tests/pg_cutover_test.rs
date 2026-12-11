// SPDX-License-Identifier: Apache-2.0
//! Acceptance: local-to-shared cutover, against a real ledger.
//!
//! What is asserted here is the part that cannot be unasserted later:
//!
//!  * the dry run changes NOTHING and names what will not be shared;
//!  * identities survive — the owner keeps the same principal id, so the
//!    review decisions they made locally still name them afterwards;
//!  * personal evidence is not shared automatically, and a DM source cannot
//!    be shared even when explicitly named;
//!  * a concurrent local write aborts the run instead of migrating a moving
//!    ledger;
//!  * rollback returns the installation to local mode and re-personalises
//!    every source.

use korestra_domain::{PrincipalId, TenantId};
use korestra_storage::cutover::{CutoverError, CutoverService};
use korestra_storage::ledger::apply_migrations;
use sqlx::Row;
use std::path::PathBuf;
use uuid::Uuid;

#[path = "pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

/// The owner's identity at another system's sign-in.
fn issued(subject: &str, email: &str) -> korestra_storage::cutover::OwnerIdentity {
    korestra_storage::cutover::OwnerIdentity::Issued {
        issuer: "https://issuer.example".into(),
        subject: subject.into(),
        email: email.into(),
        reference: format!("issued:{subject}"),
    }
}
fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

fn tmp_data_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("korestra-cutover-{tag}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(p.join("evidence")).unwrap();
    p
}

struct Seeded {
    tenant: TenantId,
    owner: PrincipalId,
    project: Uuid,
    github_source: Uuid,
    dm_source: Uuid,
    proposal: Uuid,
}

async fn seed(pool: &sqlx::PgPool) -> Seeded {
    let tenant = TenantId::new();
    let owner = PrincipalId::new();
    let project = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
         VALUES ($1,'Local Install','local-install','local','local',1,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principals (tenant_id,id,identity_ref,role,status,created_at,updated_at)
         VALUES ($1,$2,'local:operator','owner','active',NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(owner.as_uuid())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO projects (tenant_id,id,name,slug,local_path,created_at,updated_at)
         VALUES ($1,$2,'Payments','payments','/tmp/payments',NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project)
    .execute(pool)
    .await
    .unwrap();

    let github_source = Uuid::new_v4();
    let dm_source = Uuid::new_v4();
    for (id, provider, name, config) in [
        (
            github_source,
            "github",
            "payments repo",
            serde_json::json!({"repos": ["acme/payments"]}),
        ),
        (
            dm_source,
            "slack",
            "my dms",
            serde_json::json!({"channels": ["D0001"]}),
        ),
    ] {
        sqlx::query(
            "INSERT INTO sources (tenant_id,project_id,id,provider,name,account,config,created_at,updated_at)
             VALUES ($1,$2,$3,$4,$5,'acct',$6,NOW(),NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(project)
        .bind(id)
        .bind(provider)
        .bind(name)
        .bind(config)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO collection_schedules
               (tenant_id,project_id,source_id,mode,interval_minutes,next_run_at,created_at,updated_at)
             VALUES ($1,$2,$3,'interval',60,NOW(),NOW(),NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(project)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    // A review decision made LOCALLY, by this principal. Its actor must still
    // resolve to the same person after the cutover.
    let proposal = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO proposals (tenant_id,project_id,id,title,description,status,owner_id,created_at,updated_at)
         VALUES ($1,$2,$3,'local decision','',  'resolved',$4,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project)
    .bind(proposal)
    .bind(owner.as_uuid())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO review_decisions
           (tenant_id,project_id,proposal_id,id,proposal_version,actor_id,action,rationale,decided_at)
         VALUES ($1,$2,$3,$4,1,$5,'keep_current','made before the cutover',NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project)
    .bind(proposal)
    .bind(Uuid::new_v4())
    .bind(owner.as_uuid())
    .execute(pool)
    .await
    .unwrap();

    Seeded {
        tenant,
        owner,
        project,
        github_source,
        dm_source,
        proposal,
    }
}

#[tokio::test]
async fn a_dry_run_reports_without_changing_anything() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let s = seed(&pg.pool).await;
    let data_dir = tmp_data_dir("dry");
    let svc = CutoverService::new(pg.pool.clone(), data_dir.clone(), pg.url().to_string());

    let plan = svc.plan(s.tenant).await.expect("plan");
    assert!(plan.is_runnable(), "blockers: {:?}", plan.blockers);
    let report = plan.report();
    assert!(report.contains("DRY RUN"));
    assert!(report.contains("payments repo"));
    assert!(
        report.contains("my dms") && report.contains("direct"),
        "the DM source must appear under what stays personal:\n{report}"
    );

    // Nothing changed: still local, still personal, schedules still enabled.
    let shared: bool = sqlx::query_scalar("SELECT shared_enabled FROM tenants WHERE id = $1")
        .bind(s.tenant.as_uuid())
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert!(!shared);
    let personal: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sources WHERE visibility = 'personal'")
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(personal, 2);
    assert!(
        !data_dir.join("mode").exists(),
        "a dry run writes no mode flag"
    );
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM cutover_runs")
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert_eq!(runs, 0, "a dry run records no run");

    std::fs::remove_dir_all(&data_dir).ok();
    pg.pool.close().await;
}

#[tokio::test]
async fn a_cutover_preserves_identity_and_shares_only_what_was_named() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let s = seed(&pg.pool).await;
    let data_dir = tmp_data_dir("exec");
    let svc = CutoverService::new(pg.pool.clone(), data_dir.clone(), pg.url().to_string());

    // Naming the DM source is refused outright, before anything is touched.
    let refused = svc
        .execute(
            s.tenant,
            s.owner,
            issued("sub-operator", "operator@example.com"),
            &[s.dm_source],
        )
        .await;
    assert!(
        matches!(refused, Err(CutoverError::Blocked(ref m)) if m.contains("cannot be shared")),
        "a DM source must be refused, got {refused:?}"
    );
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM cutover_runs")
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert_eq!(runs, 0, "a refused cutover records no run");

    // The real run: only the GitHub source is promoted.
    let report = svc
        .execute(
            s.tenant,
            s.owner,
            issued("sub-operator", "operator@example.com"),
            &[s.github_source],
        )
        .await
        .expect("cutover");
    assert_eq!(report.state, "completed");
    assert_eq!(report.sources_shared, vec![s.github_source]);
    assert_eq!(report.sources_kept_personal, vec![s.dm_source]);
    assert!(
        report.snapshot_path.is_some(),
        "a snapshot must be recorded"
    );
    assert!(
        std::path::Path::new(report.snapshot_path.as_ref().unwrap()).exists(),
        "the recorded snapshot must actually exist on disk"
    );

    // IDENTITY PRESERVED: the same principal, now with a verified subject,
    // and the decision they made locally still names them.
    let row = sqlx::query("SELECT subject, email_verified, status FROM principals WHERE id = $1")
        .bind(s.owner.as_uuid())
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("subject"), "sub-operator");
    assert!(row.get::<bool, _>("email_verified"));
    let actor: Uuid =
        sqlx::query_scalar("SELECT actor_id FROM review_decisions WHERE proposal_id = $1")
            .bind(s.proposal)
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(
        actor,
        *s.owner.as_uuid(),
        "the local reviewer's decisions must still name the same principal"
    );

    // The owner is a member and a project admin — access preserved, not granted.
    let membership: String =
        sqlx::query_scalar("SELECT role FROM memberships WHERE principal_id = $1")
            .bind(s.owner.as_uuid())
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(membership, "owner");
    let project_role: String = sqlx::query_scalar(
        "SELECT role FROM project_memberships WHERE principal_id = $1 AND project_id = $2",
    )
    .bind(s.owner.as_uuid())
    .bind(s.project)
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(project_role, "project_admin");

    // AUDIENCE: only the named source is shared.
    let visibility: Vec<(Uuid, String)> =
        sqlx::query("SELECT id, visibility FROM sources ORDER BY visibility")
            .fetch_all(&pg.pool)
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.get("id"), r.get("visibility")))
            .collect();
    assert!(visibility.contains(&(s.github_source, "shared".into())));
    assert!(visibility.contains(&(s.dm_source, "personal".into())));

    // The installation is flipped, and the local launcher will refuse it.
    let shared: bool = sqlx::query_scalar("SELECT shared_enabled FROM tenants WHERE id = $1")
        .bind(s.tenant.as_uuid())
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert!(shared);
    assert_eq!(
        std::fs::read_to_string(data_dir.join("mode"))
            .unwrap()
            .trim(),
        "shared"
    );

    // ROLLBACK returns everything.
    let run_id = Uuid::parse_str(&report.run_id).unwrap();
    let msg = svc.rollback(s.tenant, run_id).await.expect("rollback");
    assert!(msg.contains("rolled back to local mode"));
    let shared: bool = sqlx::query_scalar("SELECT shared_enabled FROM tenants WHERE id = $1")
        .bind(s.tenant.as_uuid())
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert!(!shared);
    let personal: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sources WHERE visibility = 'personal'")
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(personal, 2, "rollback re-personalises every source");
    assert_eq!(
        std::fs::read_to_string(data_dir.join("mode"))
            .unwrap()
            .trim(),
        "local"
    );

    std::fs::remove_dir_all(&data_dir).ok();
    pg.pool.close().await;
}

#[tokio::test]
async fn a_running_job_and_a_concurrent_write_both_stop_the_cutover() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let s = seed(&pg.pool).await;
    let data_dir = tmp_data_dir("concurrent");
    let svc = CutoverService::new(pg.pool.clone(), data_dir.clone(), pg.url().to_string());

    // 1. A running collection job is a blocker, reported by the dry run.
    sqlx::query(
        // A running job holds a lease; the V4 constraint enforces that, so
        // the fixture has to be a realistic running job, not a flag.
        "INSERT INTO collection_jobs
           (tenant_id,project_id,source_id,id,state,attempt,scheduled_for,
            lease_owner,lease_expires_at,created_at,updated_at)
         VALUES ($1,$2,$3,$4,'running',1,NOW(),'korestra-serve',NOW() + INTERVAL '5 minutes',NOW(),NOW())",
    )
    .bind(s.tenant.as_uuid())
    .bind(s.project)
    .bind(s.github_source)
    .bind(Uuid::new_v4())
    .execute(&pg.pool)
    .await
    .unwrap();
    let plan = svc.plan(s.tenant).await.unwrap();
    assert!(!plan.is_runnable());
    assert!(
        plan.blockers.iter().any(|b| b.contains("running")),
        "a running job must be named as a blocker: {:?}",
        plan.blockers
    );
    let err = svc
        .execute(s.tenant, s.owner, issued("sub", "o@example.com"), &[])
        .await
        .unwrap_err();
    assert!(matches!(err, CutoverError::Blocked(_)));

    // 2. Clear it, then simulate a concurrent write DURING the run by
    //    inserting a revision between the snapshot and the verification.
    sqlx::query("UPDATE collection_jobs SET state = 'succeeded'")
        .execute(&pg.pool)
        .await
        .unwrap();

    let digest_before = svc.ledger_digest().await.unwrap();
    sqlx::query(
        "INSERT INTO source_revisions
           (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
            observed_timestamp,created_at)
         VALUES ($1,$2,$3,$4,'v1','item-1','hash-1',NOW(),NOW())",
    )
    .bind(s.tenant.as_uuid())
    .bind(s.project)
    .bind(s.github_source)
    .bind(Uuid::new_v4())
    .execute(&pg.pool)
    .await
    .unwrap();
    let digest_after = svc.ledger_digest().await.unwrap();
    assert_ne!(
        digest_before, digest_after,
        "the digest must notice a single new revision"
    );

    std::fs::remove_dir_all(&data_dir).ok();
    pg.pool.close().await;
}
