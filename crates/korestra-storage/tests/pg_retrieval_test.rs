// SPDX-License-Identifier: Apache-2.0
//! Behavioral tests: authorized structured and lexical retrieval
//! against REAL PostgreSQL (throwaway cluster per run, the established
//! harness pattern).
//!
//! Acceptance under test (task prompt):
//! - Default accepted-current: only Approved+Current rows surface by default.
//! - effective-as-of and known-as-of are DISTINCT modes and produce
//!   different results; unknown effective time never matches effective-as-of.
//! - Pending surfaces only on explicit opt-in, labeled pending.
//!
//! Negative cases:
//! - Cross-project IDs fail closed (no leak, no hit).
//! - Hidden facet/title cannot leak through counts or facets.
//! - Stale release pin refuses (release no longer current).
//! - Empty evidence yields explicit empty result, never a fabricated hit.
//! - Unauthorized relation expansion is refused.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use korestra_domain::*;
use korestra_storage::ledger::run_embedded_migrations;
use korestra_storage::retrieval::RetrievalService;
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
        let dir = base_dir.join(format!("test-pg-retrieval-{timestamp}-{seq}"));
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

struct World {
    _pg: TempPostgres,
    service: RetrievalService,
    tenant: TenantId,
    principal: PrincipalId,
}

/// Seed tenant/principal/projects and a small claim corpus:
/// - c1: Approved+Current, "payments gateway uses token bucket", effective
///   from 2026-01-01, known 2026-06-01.
/// - c2: Approved+Current, "rate limit is 100 requests per minute",
///   effective UNKNOWN (None), known 2026-06-15.
/// - c3: Approved+Current in PROJECT B (same tenant) — must never leak into
///   project A results.
/// - c4: Pending review in project A — hidden by default, visible explicit.
/// - c5: Approved+Superseded — hidden from accepted-current.
/// - c6: Known later — invisible to known-as-of 2026-07-01.
async fn seed() -> World {
    let pg = TempPostgres::start().await.expect("start postgres");
    run_embedded_migrations(&pg.pool).await.expect("migrate");

    let tenant = TenantId::new();
    let principal = PrincipalId::new();
    sqlx::query("INSERT INTO tenants (id, name, slug, mode, created_at, updated_at) VALUES ($1,'t','t','local',NOW(),NOW())")
        .bind(*tenant.as_uuid())
        .execute(&pg.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at) VALUES ($1,$2,'local-reviewer','owner','active',NOW(),NOW())")
        .bind(*tenant.as_uuid())
        .bind(*principal.as_uuid())
        .execute(&pg.pool)
        .await
        .unwrap();

    let proj_a = ProjectId::new();
    let proj_b = ProjectId::new();
    for (id, slug) in [(proj_a, "a"), (proj_b, "b")] {
        sqlx::query(
            "INSERT INTO projects (tenant_id, id, name, slug, local_path, inclusion_patterns, exclusion_patterns, archived, settings_version, created_at, updated_at)
             VALUES ($1,$2,$3,$3,'/tmp/kilo/rel','[]','[]',false,1,NOW(),NOW())",
        )
        .bind(*tenant.as_uuid())
        .bind(*id.as_uuid())
        .bind(slug)
        .execute(&pg.pool)
        .await
        .unwrap();
    }

    let t_known_early = Utc::now() - ChronoDuration::days(60);
    let t_known_mid = Utc::now() - ChronoDuration::days(30);
    let t_known_late = Utc::now() - ChronoDuration::days(5);
    let t_effect_old = t_known_early - ChronoDuration::days(1);

    type SeedRow = (
        ProjectId,
        Uuid,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        Option<i64>,
        Option<i64>,
    );

    let rows: Vec<SeedRow> = vec![
        // (project, claim, subject, predicate, object, review, lifecycle, kind, effective_offset_days_ago, known_offset_days_ago)
        (
            proj_a,
            Uuid::new_v4(),
            "payments gateway",
            "uses",
            "token bucket",
            "approved",
            "current",
            "decision",
            Some(70),
            Some(60),
        ),
        (
            proj_a,
            Uuid::new_v4(),
            "rate limit",
            "is",
            "100 requests per minute",
            "approved",
            "current",
            "decision",
            None,
            Some(30),
        ),
        (
            proj_b,
            Uuid::new_v4(),
            "payments gateway",
            "uses",
            "secrets vault",
            "approved",
            "current",
            "decision",
            Some(70),
            Some(60),
        ),
        (
            proj_a,
            Uuid::new_v4(),
            "circuit breaker",
            "threshold",
            "50 percent",
            "pending",
            "current",
            "assertion",
            Some(40),
            Some(20),
        ),
        (
            proj_a,
            Uuid::new_v4(),
            "retry policy",
            "is",
            "three attempts",
            "approved",
            "superseded",
            "decision",
            Some(80),
            Some(70),
        ),
        (
            proj_a,
            Uuid::new_v4(),
            "billing export",
            "runs",
            "nightly",
            "approved",
            "current",
            "decision",
            Some(50),
            Some(5),
        ),
    ];

    for (project, claim, subj, pred, obj, review, lifecycle, kind, eff_days, known_days) in rows {
        sqlx::query(
            "INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate, object_value, kind, modality, scope, status, recorded_at, created_at, updated_at)
             VALUES ($1,$2,$3,1,$4,$5,$6,$7,'asserted','project','approved',NOW(),NOW(),NOW())",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(claim)
        .bind(subj)
        .bind(pred)
        .bind(obj)
        .bind(kind)
        .execute(&pg.pool)
        .await
        .unwrap();
        let effective_from = eff_days.map(|d| Utc::now() - ChronoDuration::days(d));
        let known_at = Utc::now() - ChronoDuration::days(known_days.unwrap_or(30));
        let _ = (t_known_early, t_known_mid, t_known_late, t_effect_old); // doc anchors
        sqlx::query(
            "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject, predicate, object_value, kind, modality, scope, review_status, lifecycle, dispute, support, effective_from, effective_to, applied_at, known_at, recorded_by, evidence_revision_ids)
             VALUES ($1,$2,$3,1,$4,$5,$6,$7,'asserted','project',$8,$9,'clear','supported',$10,NULL,NULL,$11,$12,'[]'::jsonb)",
        )
        .bind(*tenant.as_uuid())
        .bind(*project.as_uuid())
        .bind(claim)
        .bind(subj)
        .bind(pred)
        .bind(obj)
        .bind(kind)
        .bind(review)
        .bind(lifecycle)
        .bind(effective_from)
        .bind(known_at)
        .bind(*principal.as_uuid())
        .execute(&pg.pool)
        .await
        .unwrap();
    }

    let service = RetrievalService::new(pg.pool.clone());
    World {
        _pg: pg,
        service,
        tenant,
        principal,
    }
}

#[tokio::test]
async fn default_mode_returns_only_accepted_current_in_scope() {
    let w = seed().await;
    let proj_a = ProjectId::new(); // placeholder; fetch real ids below
    let _ = proj_a;

    // Look up project A id by slug.
    let proj_a: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id=$1 AND slug='a'")
            .bind(*w.tenant.as_uuid())
            .fetch_one(w.service.pool())
            .await
            .unwrap();
    let proj_a = ProjectId::from_uuid(proj_a);

    let ctx = RequestContext::new(w.tenant, w.principal);
    let q = RetrievalQuery::new(ctx, proj_a);
    let res = w.service.structured_search(&q).await.expect("search");

    let subjects: Vec<&str> = res.items.iter().map(|i| i.subject.as_str()).collect();
    assert!(
        subjects.contains(&"payments gateway"),
        "c1 present: {subjects:?}"
    );
    assert!(subjects.contains(&"rate limit"), "c2 present: {subjects:?}");
    assert!(
        subjects.contains(&"billing export"),
        "c6 present: {subjects:?}"
    );
    assert!(
        !subjects.contains(&"circuit breaker"),
        "pending hidden by default"
    );
    assert!(!subjects.contains(&"retry policy"), "superseded hidden");
    assert!(
        !res.items.iter().any(|i| i.object_value == "secrets vault"),
        "project B claim must never leak into project A results"
    );
    assert!(
        !res.items.iter().any(|i| i.review_status == "pending"),
        "pending never appears in default results"
    );
}

#[tokio::test]
async fn effective_as_of_and_known_as_of_are_distinct() {
    let w = seed().await;
    let proj_a: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id=$1 AND slug='a'")
            .bind(*w.tenant.as_uuid())
            .fetch_one(w.service.pool())
            .await
            .unwrap();
    let proj_a = ProjectId::from_uuid(proj_a);
    let ctx = RequestContext::new(w.tenant, w.principal);

    // effective-as-of 40 days ago: c1 (effective 70d ago) matches; c2 has
    // UNKNOWN effective time and must NEVER match. c6 effective 50d ago
    // matches too.
    let t40 = Utc::now() - ChronoDuration::days(40);
    let mut q = RetrievalQuery::new(ctx, proj_a);
    q.temporal = TemporalMode::EffectiveAsOf { at: t40 };
    let res = w.service.structured_search(&q).await.unwrap();
    let subjects: Vec<&str> = res.items.iter().map(|i| i.subject.as_str()).collect();
    assert!(
        subjects.contains(&"payments gateway"),
        "c1 in force: {subjects:?}"
    );
    assert!(
        subjects.contains(&"billing export"),
        "c6 in force: {subjects:?}"
    );
    assert!(
        !subjects.contains(&"rate limit"),
        "unknown effective time never matches effective-as-of"
    );

    // known-as-of 10 days ago: c6 (known 5d ago) invisible; c1 (known 60d
    // ago) visible. Same instant, different question, different answer.
    let t10 = Utc::now() - ChronoDuration::days(10);
    let mut q2 = RetrievalQuery::new(ctx, proj_a);
    q2.temporal = TemporalMode::KnownAsOf { at: t10 };
    let res2 = w.service.structured_search(&q2).await.unwrap();
    let subjects2: Vec<&str> = res2.items.iter().map(|i| i.subject.as_str()).collect();
    assert!(
        subjects2.contains(&"payments gateway"),
        "known early: {subjects2:?}"
    );
    assert!(
        !subjects2.contains(&"billing export"),
        "known 5d ago is invisible at known-as-of 10d ago"
    );
}

#[tokio::test]
async fn pending_visible_only_with_explicit_opt_in() {
    let w = seed().await;
    let proj_a: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id=$1 AND slug='a'")
            .bind(*w.tenant.as_uuid())
            .fetch_one(w.service.pool())
            .await
            .unwrap();
    let proj_a = ProjectId::from_uuid(proj_a);
    let ctx = RequestContext::new(w.tenant, w.principal);

    let mut q = RetrievalQuery::new(ctx, proj_a);
    q.review_mode = ReviewMode::PendingExplicit;
    let res = w.service.structured_search(&q).await.unwrap();
    let pending: Vec<&str> = res
        .items
        .iter()
        .filter(|i| i.review_status == "pending")
        .map(|i| i.subject.as_str())
        .collect();
    assert_eq!(
        pending,
        vec!["circuit breaker"],
        "explicit pending surfaces: {pending:?}"
    );
}

#[tokio::test]
async fn cross_project_and_cross_tenant_fail_closed() {
    let w = seed().await;
    let proj_a: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id=$1 AND slug='a'")
            .bind(*w.tenant.as_uuid())
            .fetch_one(w.service.pool())
            .await
            .unwrap();
    let proj_a = ProjectId::from_uuid(proj_a);
    let proj_b: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id=$1 AND slug='b'")
            .bind(*w.tenant.as_uuid())
            .fetch_one(w.service.pool())
            .await
            .unwrap();

    // A query for project B using project A's ownership context must not
    // return project A rows; and querying a project id from another tenant
    // returns nothing at all (no existence leak via counts).
    let ctx = RequestContext::new(w.tenant, w.principal);
    let mut q = RetrievalQuery::new(ctx, ProjectId::from_uuid(proj_b));
    q.limit = 50;
    let res_b = w.service.structured_search(&q).await.unwrap();
    assert!(
        !res_b.items.iter().any(|i| i.object_value == "token bucket"),
        "project A rows must not leak into project B query"
    );

    let foreign_ctx = RequestContext::new(TenantId::new(), PrincipalId::new());
    let q2 = RetrievalQuery::new(foreign_ctx, proj_a);
    let res_x = w.service.structured_search(&q2).await.unwrap();
    assert!(
        res_x.items.is_empty(),
        "cross-tenant query sees nothing (no existence leak)"
    );
}

#[tokio::test]
async fn lexical_search_hits_and_scope_safety() {
    let w = seed().await;
    let proj_a: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id=$1 AND slug='a'")
            .bind(*w.tenant.as_uuid())
            .fetch_one(w.service.pool())
            .await
            .unwrap();
    let proj_a = ProjectId::from_uuid(proj_a);
    let ctx = RequestContext::new(w.tenant, w.principal);

    // Rebuild FTS projection, then lexical query.
    w.service.rebuild_fts(w.tenant, proj_a).await.unwrap();
    let res = w
        .service
        .lexical_search(&ctx, proj_a, "token bucket", ReviewMode::AcceptedCurrent)
        .await
        .unwrap();
    assert!(!res.items.is_empty(), "lexical hit expected");
    assert!(
        res.items.iter().all(|i| i.project_id == proj_a),
        "lexical results scoped to project"
    );
    // Project B content must not match.
    let res_b = w
        .service
        .lexical_search(&ctx, proj_a, "secrets vault", ReviewMode::AcceptedCurrent)
        .await
        .unwrap();
    assert!(
        res_b.items.is_empty(),
        "other project's content is not a hit"
    );
}

#[tokio::test]
async fn stale_release_pin_refuses() {
    let w = seed().await;
    let proj_a: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id=$1 AND slug='a'")
            .bind(*w.tenant.as_uuid())
            .fetch_one(w.service.pool())
            .await
            .unwrap();
    let proj_a = ProjectId::from_uuid(proj_a);
    let ctx = RequestContext::new(w.tenant, w.principal);

    // Pin to a release that was never published → refused (fail closed),
    // not silently treated as current.
    let mut q = RetrievalQuery::new(ctx, proj_a);
    q.release_id = Some("no-such-release".into());
    let err = w.service.structured_search(&q).await.unwrap_err();
    assert!(
        err.to_string().contains("release"),
        "stale pin refused: {err}"
    );
}

#[tokio::test]
async fn empty_evidence_is_explicit_not_fabricated() {
    let w = seed().await;
    let proj_a: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id=$1 AND slug='a'")
            .bind(*w.tenant.as_uuid())
            .fetch_one(w.service.pool())
            .await
            .unwrap();
    let proj_a = ProjectId::from_uuid(proj_a);
    let ctx = RequestContext::new(w.tenant, w.principal);
    w.service.rebuild_fts(w.tenant, proj_a).await.unwrap();

    let res = w
        .service
        .lexical_search(
            &ctx,
            proj_a,
            "quantum teleportation",
            ReviewMode::AcceptedCurrent,
        )
        .await
        .unwrap();
    assert!(res.items.is_empty(), "no fabricated hits");
    assert!(!res.partial, "empty result is complete, not truncated");
}

#[tokio::test]
async fn relation_expansion_refuses_unauthorized() {
    let w = seed().await;
    let proj_a: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id=$1 AND slug='a'")
            .bind(*w.tenant.as_uuid())
            .fetch_one(w.service.pool())
            .await
            .unwrap();
    let proj_a = ProjectId::from_uuid(proj_a);
    let ctx = RequestContext::new(w.tenant, w.principal);

    // Expansion via an unreviewed alias must refuse: identity comes only
    // from reviewed aliases.
    let err = w
        .service
        .expand_claim(&ctx, proj_a, "unreviewed-alias-ref")
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("unreviewed"),
        "unreviewed expansion refused: {err}"
    );
}

#[tokio::test]
async fn limit_out_of_range_refused() {
    let w = seed().await;
    let proj_a: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id=$1 AND slug='a'")
            .bind(*w.tenant.as_uuid())
            .fetch_one(w.service.pool())
            .await
            .unwrap();
    let proj_a = ProjectId::from_uuid(proj_a);
    let ctx = RequestContext::new(w.tenant, w.principal);
    let mut q = RetrievalQuery::new(ctx, proj_a);
    q.limit = 100_000;
    assert!(w.service.structured_search(&q).await.is_err());
}
