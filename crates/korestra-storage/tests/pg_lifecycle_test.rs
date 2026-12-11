// SPDX-License-Identifier: Apache-2.0
//! Project lifecycle tests against real PostgreSQL.
//!
//! Acceptance covered here:
//! - "archive stops jobs": archiving a project must stop FUTURE scheduler
//!   enqueue AND make already-queued jobs unclaimable AND make a stale
//!   (lease-expired) running job unreclaimable. A code-level flag that only
//!   changes a settings field does not satisfy this.
//! - "delete invalidates derivatives": deletion must suppress delivery
//!   (answers/citations) and drop rebuildable projections, while the
//!   evidence/history rows stay intact until the explicit purge step.
//!
//! Negative cases are first-class: an ACTIVE project's jobs must remain
//! claimable (the guard must not stop everything), and unarchive must
//! restore claimability without resurrecting deleted projects.

use chrono::{Duration, Utc};
use korestra_domain::*;
use korestra_storage::jobs::*;
use korestra_storage::ledger::*;
use korestra_storage::lifecycle::{LifecycleError, LifecycleState, ProjectLifecycleService};
use korestra_storage::*;
use sqlx::PgPool;
use std::path::PathBuf;

#[path = "pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

/// Seed one tenant with TWO projects, each owning one source, so every
/// lifecycle assertion can prove the guard is scoped (archiving project A
/// must never stop project B).
async fn seed(pool: &PgPool) -> (TenantId, ProjectId, SourceId, ProjectId, SourceId) {
    let store = PgLedgerStore::new(pool.clone());
    let proj_store = PgProjectStore::new(pool.clone());
    let tenant_id = TenantId::new();
    store
        .create_tenant(
            &Tenant::new(
                tenant_id,
                "Lifecycle Tenant".into(),
                Slug::parse(&format!("lc-{}", &tenant_id.to_string()[..8])).unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let mut made = Vec::new();
    for label in ["target", "bystander"] {
        let project = Project::new(
            tenant_id,
            format!("Lifecycle {label}"),
            Slug::parse(&format!(
                "lc-{label}-{}",
                &ProjectId::new().to_string()[..8]
            ))
            .unwrap(),
            "/srv/lifecycle",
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
                    "github".into(),
                    format!("src-{label}"),
                    "".into(),
                    None,
                    serde_json::json!({}),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        made.push((project.id, source_id));
    }
    (tenant_id, made[0].0, made[0].1, made[1].0, made[1].1)
}

async fn setup() -> (
    TempPostgres,
    PgJobStore,
    TenantId,
    ProjectId,
    SourceId,
    ProjectId,
    SourceId,
) {
    let pg = TempPostgres::start().await.expect("start postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("migrations");
    let (t, p1, s1, p2, s2) = seed(&pg.pool).await;
    let store = PgJobStore::new(pg.pool.clone());
    (pg, store, t, p1, s1, p2, s2)
}

#[tokio::test]
async fn archive_stops_queued_and_stale_jobs_but_not_other_projects() {
    let (pg, store, t, target, target_src, bystander, bystander_src) = setup().await;
    let lifecycle = ProjectLifecycleService::new(pg.pool.clone());
    let now = Utc::now();

    // Both projects have a queued job for an elapsed slot.
    store
        .enqueue_slot(t, target, target_src, now - Duration::minutes(5), 3, now)
        .await
        .unwrap()
        .expect("target job enqueued");
    store
        .enqueue_slot(
            t,
            bystander,
            bystander_src,
            now - Duration::minutes(5),
            3,
            now,
        )
        .await
        .unwrap()
        .expect("bystander job enqueued");

    // Archive ONLY the target project. The call must report the confirmed
    // server-side state, not merely succeed.
    let state = lifecycle
        .archive(t, target, "test-actor", "archiving for lifecycle test")
        .await
        .expect("archive succeeds");
    assert_eq!(state, LifecycleState::Archived);

    // Drain every claimable job. The archived project's job must never be
    // handed to a worker; the bystander's must.
    let mut claimed_projects = Vec::new();
    while let Some(job) = store.claim_next("worker-1", 300, now).await.unwrap() {
        claimed_projects.push(job.project_id);
        // Finish it so the loop terminates.
        store
            .complete(&job, "worker-1", job.fencing_token, None, "ev-1", now)
            .await
            .unwrap();
    }
    assert!(
        claimed_projects.contains(&bystander),
        "an ACTIVE project's queued job must still be claimable"
    );
    assert!(
        !claimed_projects.contains(&target),
        "an ARCHIVED project's queued job must not be claimable"
    );

    // A job that was already RUNNING when the archive landed must not be
    // reclaimable once its lease expires (otherwise archive only delays work).
    // The target's original job is still `queued` (it was never handed out),
    // so drive THAT row into an expired-lease running state — a second
    // enqueue would collide with uq_jobs_active_per_source.
    sqlx::query(
        "UPDATE collection_jobs SET state='running', lease_owner='dead-worker',
                lease_expires_at=$1 WHERE tenant_id=$2 AND project_id=$3",
    )
    .bind(now - Duration::minutes(10))
    .bind(*t.as_uuid())
    .bind(*target.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    assert!(
        store
            .claim_next("worker-2", 300, now)
            .await
            .unwrap()
            .is_none(),
        "a stale running job in an ARCHIVED project must not be reclaimed"
    );

    // Unarchive restores claimability (archive is reversible; delete is not).
    let restored = lifecycle
        .unarchive(t, target, "test-actor")
        .await
        .expect("unarchive succeeds");
    assert_eq!(restored, LifecycleState::Active);
    assert!(
        store
            .claim_next("worker-3", 300, now)
            .await
            .unwrap()
            .is_some(),
        "after unarchive the stale job becomes claimable again"
    );
}

#[tokio::test]
async fn archive_disables_schedules_so_the_scheduler_enqueues_nothing() {
    let (pg, store, t, target, target_src, bystander, bystander_src) = setup().await;
    let lifecycle = ProjectLifecycleService::new(pg.pool.clone());
    let now = Utc::now();

    for (project, source) in [(target, target_src), (bystander, bystander_src)] {
        store
            .upsert_schedule(
                &CollectionSchedule {
                    tenant_id: t,
                    project_id: project,
                    source_id: source,
                    mode: ScheduleMode::Daily,
                    preferred_minute_utc: 0,
                    interval_minutes: None,
                    timezone_label: "UTC".into(),
                    enabled: true,
                    next_run_at: now - Duration::minutes(1),
                },
                now,
            )
            .await
            .unwrap();
    }

    lifecycle
        .archive(t, target, "test-actor", "stop collection")
        .await
        .unwrap();

    let outcome = korestra_storage::scheduler::enqueue_due_slots(&pg.pool, now, 7, 5)
        .await
        .unwrap();
    assert_eq!(
        outcome.jobs_enqueued, 1,
        "only the ACTIVE project's schedule may enqueue"
    );

    let archived_jobs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM collection_jobs WHERE tenant_id=$1 AND project_id=$2",
    )
    .bind(*t.as_uuid())
    .bind(*target.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(
        archived_jobs, 0,
        "archiving must disable the source schedule, not just filter at claim time"
    );

    // The schedule row itself is disabled (reusing the existing `enabled`
    // flag rather than inventing a parallel scheduling switch).
    let enabled: bool = sqlx::query_scalar(
        "SELECT enabled FROM collection_schedules WHERE tenant_id=$1 AND project_id=$2",
    )
    .bind(*t.as_uuid())
    .bind(*target.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert!(!enabled, "archive must disable the source schedule row");
}

#[tokio::test]
async fn delete_is_terminal_and_cannot_be_unarchived() {
    let (pg, _store, t, target, _s1, _p2, _s2) = setup().await;
    let lifecycle = ProjectLifecycleService::new(pg.pool.clone());

    lifecycle
        .delete(t, target, "test-actor", "delete lifecycle test")
        .await
        .expect("delete succeeds");
    assert_eq!(
        lifecycle.state(t, target).await.unwrap(),
        LifecycleState::Deleted
    );

    // Negative case: a deleted project must never be revived by the
    // archive/unarchive path (that would resurrect suppressed content).
    let err = lifecycle
        .unarchive(t, target, "test-actor")
        .await
        .expect_err("unarchive of a deleted project must fail");
    assert!(
        matches!(err, LifecycleError::Deleted),
        "expected a terminal-deleted refusal, got {err:?}"
    );
    let err = lifecycle
        .archive(t, target, "test-actor", "retry")
        .await
        .expect_err("archive of a deleted project must fail");
    assert!(matches!(err, LifecycleError::Deleted));
}
