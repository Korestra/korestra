// SPDX-License-Identifier: Apache-2.0
//! Remediation R2a: the scheduler that turns due `collection_schedules`
//! into queued jobs, with bounded catch-up, against real PostgreSQL 18.
//!
//! Implemented `due_slots`/`enqueue_slot` but nothing called them on a
//! wall-clock tick. This closes that gap.

use std::path::PathBuf;
use std::process::{Child, Command};

use chrono::{DateTime, Duration, Utc};
use korestra_domain::*;
use korestra_storage::jobs::*;
use korestra_storage::ledger::*;
use korestra_storage::projects::PgProjectStore;
use korestra_storage::scheduler::enqueue_due_slots;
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
        let dir = base_dir.join(format!("test-pg-sched-{timestamp}-{seq}"));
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
                "Sched Tenant".into(),
                Slug::parse(&format!("sc-{}", &tenant_id.to_string()[..8])).unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let project = Project::new(
        tenant_id,
        "Sched Project".into(),
        Slug::parse(&format!("scp-{}", &ProjectId::new().to_string()[..8])).unwrap(),
        "/srv/sched",
        vec![],
        vec![],
    )
    .unwrap();
    proj_store.create_project(&project).await.unwrap();
    let mut ids = Vec::new();
    for name in ["sched-a", "sched-b"] {
        let id = SourceId::new();
        store
            .create_source(
                &Source::new(
                    tenant_id,
                    project.id,
                    id,
                    "fixture".into(),
                    name.into(),
                    "".into(),
                    None,
                    serde_json::json!({}),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        ids.push(id);
    }
    (tenant_id, project.id, ids[0], ids[1])
}

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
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
    let (ts, p, s1, s2) = seed(&pg.pool).await;
    let store = PgJobStore::new(pg.pool.clone());
    (pg, store, ts, p, s1, s2)
}

#[tokio::test]
async fn due_schedule_becomes_a_queued_job_and_advances_next_run() {
    let (pg, store, t, p, s, _s2) = setup().await;
    let now = Utc::now();
    // A daily schedule whose next run was one minute ago.
    store
        .upsert_schedule(
            &CollectionSchedule {
                tenant_id: t,
                project_id: p,
                source_id: s,
                mode: ScheduleMode::Daily,
                preferred_minute_utc: 120,
                interval_minutes: None,
                timezone_label: "UTC".into(),
                enabled: true,
                next_run_at: now - Duration::minutes(1),
            },
            now,
        )
        .await
        .unwrap();

    let outcome = enqueue_due_slots(&pg.pool, now, 5, 3).await.unwrap();
    assert_eq!(outcome.schedules_scanned, 1);
    assert_eq!(outcome.jobs_enqueued, 1);

    // Exactly one queued job, and the schedule moved strictly forward.
    let (state,): (String,) = sqlx::query_as(
        "SELECT state FROM collection_jobs WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(state, "queued");
    let next: (DateTime<Utc>,) = sqlx::query_as(
        "SELECT next_run_at FROM collection_schedules WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert!(next.0 > now, "next_run_at must advance past now");
}

#[tokio::test]
async fn rerunning_the_scheduler_is_idempotent_per_slot() {
    let (pg, store, t, p, s, _s2) = setup().await;
    let now = Utc::now();
    store
        .upsert_schedule(
            &CollectionSchedule {
                tenant_id: t,
                project_id: p,
                source_id: s,
                mode: ScheduleMode::Interval,
                preferred_minute_utc: 0,
                interval_minutes: Some(30),
                timezone_label: "UTC".into(),
                enabled: true,
                next_run_at: now - Duration::minutes(1),
            },
            now,
        )
        .await
        .unwrap();

    let first = enqueue_due_slots(&pg.pool, now, 5, 3).await.unwrap();
    assert_eq!(first.jobs_enqueued, 1);
    // Second call at the same instant: the schedule has advanced, no new slot.
    let second = enqueue_due_slots(&pg.pool, now, 5, 3).await.unwrap();
    assert_eq!(second.jobs_enqueued, 0);
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM collection_jobs WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
    )
    .bind(*t.as_uuid())
    .bind(*p.as_uuid())
    .bind(*s.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn missed_days_catch_up_is_bounded_and_coalesced() {
    let (pg, store, tenant, project, source, _s2) = setup().await;
    // Daily at 02:00; schedule is 10 days stale. Cap = 2 missed slots.
    let next_run = t("2026-09-01T02:00:00Z");
    let now = t("2026-09-11T12:00:00Z");
    store
        .upsert_schedule(
            &CollectionSchedule {
                tenant_id: tenant,
                project_id: project,
                source_id: source,
                mode: ScheduleMode::Daily,
                preferred_minute_utc: 120,
                interval_minutes: None,
                timezone_label: "UTC".into(),
                enabled: true,
                next_run_at: next_run,
            },
            now,
        )
        .await
        .unwrap();

    let outcome = enqueue_due_slots(&pg.pool, now, 2, 3).await.unwrap();
    // The store permits one active run per source: the two capped missed slots
    // coalesce into a single catch-up run, with the rest recorded as absorbed.
    assert_eq!(outcome.jobs_enqueued, 1, "one active run per source");
    assert_eq!(
        outcome.slots_coalesced, 1,
        "older slot is absorbed, not hidden"
    );
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM collection_jobs WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(*source.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    // The schedule advances past now regardless (no re-fire for the same window).
    let (next,): (DateTime<Utc>,) = sqlx::query_as(
        "SELECT next_run_at FROM collection_schedules WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(*source.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert!(next > now);
}

#[tokio::test]
async fn disabled_schedules_are_not_enqueued() {
    let (pg, store, t, p, s, _s2) = setup().await;
    let now = Utc::now();
    store
        .upsert_schedule(
            &CollectionSchedule {
                tenant_id: t,
                project_id: p,
                source_id: s,
                mode: ScheduleMode::Daily,
                preferred_minute_utc: 120,
                interval_minutes: None,
                timezone_label: "UTC".into(),
                enabled: false,
                next_run_at: now - Duration::days(1),
            },
            now,
        )
        .await
        .unwrap();
    let outcome = enqueue_due_slots(&pg.pool, now, 5, 3).await.unwrap();
    assert_eq!(outcome.jobs_enqueued, 0);
}

#[tokio::test]
async fn scheduler_advances_only_the_target_schedule() {
    let (pg, store, tenant, project, s1, s2) = setup().await;
    let now = Utc::now();
    let schedule = |source: SourceId, next: DateTime<Utc>| CollectionSchedule {
        tenant_id: tenant,
        project_id: project,
        source_id: source,
        mode: ScheduleMode::Daily,
        preferred_minute_utc: 120,
        interval_minutes: None,
        timezone_label: "UTC".into(),
        enabled: true,
        next_run_at: next,
    };
    store
        .upsert_schedule(&schedule(s1, now - Duration::minutes(1)), now)
        .await
        .unwrap();
    // Future schedule must not be touched.
    store
        .upsert_schedule(&schedule(s2, now + Duration::hours(5)), now)
        .await
        .unwrap();
    let outcome = enqueue_due_slots(&pg.pool, now, 5, 3).await.unwrap();
    assert_eq!(outcome.schedules_scanned, 1);
    assert_eq!(outcome.jobs_enqueued, 1);
    let (count_s2,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM collection_jobs WHERE tenant_id=$1 AND project_id=$2 AND source_id=$3",
    )
    .bind(*tenant.as_uuid())
    .bind(*project.as_uuid())
    .bind(*s2.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    assert_eq!(count_s2, 0, "future schedule must remain untouched");
}
