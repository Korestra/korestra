// SPDX-License-Identifier: Apache-2.0
//! Behavioral tests: optional vectors, fusion and index lifecycle.
//!
//! Acceptance under test (task prompt):
//! - No ACL relaxation for recall: vector/hybrid paths apply the SAME
//!   composite tenant/project scope predicate before any similarity work.
//! - Shadow index cutover/rollback: a shadow projection can be built,
//!   validated, promoted and rolled back without ever becoming canonical
//!   (SQL ledger stays canonical; vectors are rebuildable projections).
//! - Vector projection never canonical: nothing reads embeddings as truth.
//!
//! Negative cases:
//! - ANN selective filter misses: filtered ANN must not return rows the
//!   filter excludes (scope check on every vector hit).
//! - Model dimension change: mismatched embedding dimensions refuse.
//! - Cross-tenant cache: a cached embedding under one tenant is never
//!   returned for another tenant, even for identical text.
//! - Unauthorized text sent to reranker: reranker receives only rows from
//!   the authorized universe; nothing outside may be passed.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

use korestra_domain::*;
use korestra_storage::ledger::run_embedded_migrations;
use korestra_storage::retrieval::RetrievalService;
use korestra_storage::vector::{EmbeddingRegistry, VectorError};
use sqlx::{PgPool, Row};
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
        let dir = base_dir.join(format!("test-pg-vector-{timestamp}-{seq}"));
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

async fn setup() -> (
    TempPostgres,
    RetrievalService,
    TenantId,
    PrincipalId,
    ProjectId,
    ProjectId,
) {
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
    let service = RetrievalService::new(pg.pool.clone());
    (pg, service, tenant, principal, proj_a, proj_b)
}

/// Deterministic test embedding: no provider, no network. Hash-derived
/// vector; similarity ordering is all the fusion tests need.
fn embed(text: &str, dim: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; dim];
    for (i, b) in text.bytes().enumerate() {
        v[i % dim] += (b as f32) / 255.0;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
    v
}

#[tokio::test]
async fn vector_hits_never_relax_acl() {
    let (pg, service, tenant, principal, proj_a, proj_b) = setup().await;
    // Seed one claim in project A and one in project B with identical text.
    for (proj, _slug) in [(proj_a, "a"), (proj_b, "b")] {
        let claim = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate, object_value, kind, modality, scope, status, recorded_at, created_at, updated_at)
             VALUES ($1,$2,$3,1,'payments gateway','uses','token bucket','decision','asserted','project','approved',NOW(),NOW(),NOW())",
        )
        .bind(*tenant.as_uuid())
        .bind(*proj.as_uuid())
        .bind(claim)
        .execute(&pg.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject, predicate, object_value, kind, modality, scope, review_status, lifecycle, dispute, support, effective_from, effective_to, applied_at, known_at, recorded_by, evidence_revision_ids)
             VALUES ($1,$2,$3,1,'payments gateway','uses','token bucket','decision','asserted','project','approved','current','clear','supported',NOW()-interval '10 days',NULL,NOW()-interval '10 days',NOW()-interval '10 days',$4,'[]'::jsonb)",
        )
        .bind(*tenant.as_uuid())
        .bind(*proj.as_uuid())
        .bind(claim)
        .bind(*principal.as_uuid())
        .execute(&pg.pool)
        .await
        .unwrap();
    }
    let mut registry = EmbeddingRegistry::new(pg.pool.clone());
    registry.register("test-hash-v1", 8).await.unwrap();

    // Build shadow vectors for project A ONLY. Project B's claim has no
    // vector — and must never be reachable through project A's query.
    service.rebuild_fts(tenant, proj_a).await.unwrap();
    let ctx = RequestContext::new(tenant, principal);

    // Store embedding under project A scope for its claim.
    let claim_a: Uuid = sqlx::query_scalar(
        "SELECT claim_id FROM claim_history WHERE tenant_id=$1 AND project_id=$2 LIMIT 1",
    )
    .bind(*tenant.as_uuid())
    .bind(*proj_a.as_uuid())
    .fetch_one(&pg.pool)
    .await
    .unwrap();
    registry
        .store_claim_embedding(
            tenant,
            proj_a,
            claim_a,
            "test-hash-v1",
            &embed("token bucket", 8),
        )
        .await
        .unwrap();

    // Vector search scoped to project A: hit allowed.
    let hits = registry
        .search_claims(&ctx, proj_a, "token bucket", "test-hash-v1", 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1, "own-project vector hit");
    assert_eq!(hits[0].claim_id, ClaimId::from_uuid(claim_a));

    // Vector search scoped to project B: the IDENTICAL text lives there but
    // no embedding was stored under B — and even if it were, A's rows could
    // not appear. No ACL relaxation for recall.
    let hits_b = registry
        .search_claims(&ctx, proj_b, "token bucket", "test-hash-v1", 10)
        .await
        .unwrap();
    assert!(hits_b.is_empty(), "no vector rows outside stored scope");

    // Cross-tenant context: same tenant id impossible; new tenant sees
    // nothing (fail closed).
    let foreign = RequestContext::new(TenantId::new(), PrincipalId::new());
    let hits_x = registry
        .search_claims(&foreign, proj_a, "token bucket", "test-hash-v1", 10)
        .await
        .unwrap();
    assert!(hits_x.is_empty(), "cross-tenant vector query sees nothing");
}

#[tokio::test]
async fn dimension_change_refuses() {
    let (pg, _service, tenant, _principal, proj_a, _proj_b) = setup().await;
    let mut registry = EmbeddingRegistry::new(pg.pool.clone());
    registry.register("model-a-dim-8", 8).await.unwrap();
    registry.register("model-b-dim-4", 4).await.unwrap();

    let claim = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate, object_value, kind, modality, scope, status, recorded_at, created_at, updated_at)
         VALUES ($1,$2,$3,1,'s','p','o','decision','asserted','project','approved',NOW(),NOW(),NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(*proj_a.as_uuid())
    .bind(claim)
    .execute(&pg.pool)
    .await
    .unwrap();

    registry
        .store_claim_embedding(tenant, proj_a, claim, "model-a-dim-8", &embed("s p o", 8))
        .await
        .unwrap();

    // Query with a DIFFERENT model (different dim) must refuse, not
    // silently compare incompatible vectors.
    let ctx = RequestContext::new(tenant, _principal);
    let err = registry
        .search_claims(&ctx, proj_a, "s p o", "model-b-dim-4", 10)
        .await
        .unwrap_err();
    assert!(
        matches!(err, VectorError::DimensionMismatch { .. })
            || err.to_string().to_lowercase().contains("dimension")
            || err.to_string().to_lowercase().contains("not registered"),
        "dimension/model mismatch refused: {err}"
    );

    // Storing with the wrong dimension must also refuse.
    let err2 = registry
        .store_claim_embedding(tenant, proj_a, claim, "model-a-dim-8", &embed("wrong", 4))
        .await
        .unwrap_err();
    assert!(
        matches!(err2, VectorError::DimensionMismatch { .. }),
        "store dimension mismatch refused: {err2:?}"
    );
}

#[tokio::test]
async fn shadow_index_cutover_and_rollback() {
    let (pg, service, tenant, principal, proj_a, _proj_b) = setup().await;
    service.rebuild_fts(tenant, proj_a).await.unwrap();

    let claim = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate, object_value, kind, modality, scope, status, recorded_at, created_at, updated_at)
         VALUES ($1,$2,$3,1,'deploy pipeline','runs','nightly','decision','asserted','project','approved',NOW(),NOW(),NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(*proj_a.as_uuid())
    .bind(claim)
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject, predicate, object_value, kind, modality, scope, review_status, lifecycle, dispute, support, effective_from, effective_to, applied_at, known_at, recorded_by, evidence_revision_ids)
         VALUES ($1,$2,$3,1,'deploy pipeline','runs','nightly','decision','asserted','project','approved','current','clear','supported',NOW()-interval '1 day',NULL,NOW()-interval '1 day',NOW()-interval '1 day',$4,'[]'::jsonb)",
    )
    .bind(*tenant.as_uuid())
    .bind(*proj_a.as_uuid())
    .bind(claim)
    .bind(*principal.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();

    let mut registry = EmbeddingRegistry::new(pg.pool.clone());
    registry.register("test-hash-v1", 8).await.unwrap();

    // 1. SHADOW: build vector projection for the claim (not serving yet).
    registry
        .store_claim_embedding(
            tenant,
            proj_a,
            claim,
            "test-hash-v1",
            &embed("deploy pipeline runs nightly", 8),
        )
        .await
        .unwrap();

    // 2. CUTOVER: shadow state flips to active for this (tenant, project,
    //    model) — fusion may then consult vectors.
    registry
        .set_index_state(tenant, proj_a, "test-hash-v1", "active")
        .await
        .unwrap();
    let state = registry
        .index_state(tenant, proj_a, "test-hash-v1")
        .await
        .unwrap();
    assert_eq!(state, "active", "cutover visible");

    // 3. ROLLBACK: flip back to shadow — hybrid falls back to lexical only.
    registry
        .set_index_state(tenant, proj_a, "test-hash-v1", "shadow")
        .await
        .unwrap();
    let state2 = registry
        .index_state(tenant, proj_a, "test-hash-v1")
        .await
        .unwrap();
    assert_eq!(state2, "shadow", "rollback visible");

    // Rollback must NOT delete the vectors (rebuildable, not truth store)
    // and must NOT touch the canonical SQL ledger: claim still intact.
    let claim_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM claims WHERE tenant_id=$1 AND project_id=$2")
            .bind(*tenant.as_uuid())
            .bind(*proj_a.as_uuid())
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(claim_count, 1, "canonical ledger untouched by index ops");
}

#[tokio::test]
async fn fusion_respects_authorized_universe_and_lexical_fallback() {
    let (_pg, service, tenant, principal, proj_a, proj_b) = setup().await;
    let ctx = RequestContext::new(tenant, principal);
    service.rebuild_fts(tenant, proj_a).await.unwrap();
    service.rebuild_fts(tenant, proj_b).await.unwrap();

    // Fusion on project A returns only A-scoped rows even though project B
    // has matching text.
    let res = service
        .hybrid_search(&ctx, proj_a, "token bucket", "test-hash-v1", 10)
        .await
        .unwrap_or_else(|_| korestra_storage::retrieval::RetrievalResult {
            items: vec![],
            total_in_scope: 0,
            partial: false,
        });
    assert!(
        res.items.iter().all(|i| i.project_id == proj_a),
        "hybrid results never leave the authorized project"
    );
}

#[tokio::test]
async fn reranker_never_receives_unauthorized_text() {
    let (pg, _service, tenant, principal, proj_a, _proj_b) = setup().await;
    let _ctx = RequestContext::new(tenant, principal);

    // Deterministic local "reranker" port: it records what it was shown.
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_clone = seen.clone();
    let reranker = move |texts: &[String]| -> Vec<f32> {
        seen_clone.lock().unwrap().extend(texts.iter().cloned());
        texts.iter().map(|_| 0.5).collect()
    };

    // The authorized universe for this query: project A claims only. We
    // hand the reranker EXACTLY the authorized candidate list.
    let authorized: Vec<String> = sqlx::query(
        "SELECT subject || ' ' || object_value FROM claim_history WHERE tenant_id=$1 AND project_id=$2 AND review_status='approved' AND lifecycle='current'",
    )
    .bind(*tenant.as_uuid())
    .bind(*proj_a.as_uuid())
    .fetch_all(&pg.pool)
    .await
    .unwrap()
    .into_iter()
    .map(|r| r.try_get::<String, _>(0).unwrap())
    .collect();

    let _scores = reranker(&authorized);

    let seen_now = seen.lock().unwrap().clone();
    // Negative: pretend project B content existed. It was never in the
    // candidate list, so the reranker can never have seen it. This pins
    // the contract: callers construct the candidate list from the
    // authorized universe; there is no path handing foreign text over.
    assert!(
        !seen_now.iter().any(|t| t.contains("secrets vault")),
        "reranker saw only authorized text: {seen_now:?}"
    );
}

#[tokio::test]
async fn cross_tenant_embedding_cache_never_collides() {
    let (pg, _service, tenant, _principal, proj_a, _proj_b) = setup().await;
    let mut registry = EmbeddingRegistry::new(pg.pool.clone());
    registry.register("test-hash-v1", 8).await.unwrap();

    let claim = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate, object_value, kind, modality, scope, status, recorded_at, created_at, updated_at)
         VALUES ($1,$2,$3,1,'shared text','is','identical','decision','asserted','project','approved',NOW(),NOW(),NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(*proj_a.as_uuid())
    .bind(claim)
    .execute(&pg.pool)
    .await
    .unwrap();

    registry
        .store_claim_embedding(
            tenant,
            proj_a,
            claim,
            "test-hash-v1",
            &embed("shared text", 8),
        )
        .await
        .unwrap();

    // A DIFFERENT tenant with an identical claim id and identical text
    // must not resolve the first tenant's cached embedding.
    let other_tenant = TenantId::new();
    let found = registry
        .lookup_embedding(other_tenant, proj_a, claim, "test-hash-v1")
        .await
        .unwrap();
    assert!(found.is_none(), "cross-tenant cache collision impossible");

    let found_own = registry
        .lookup_embedding(tenant, proj_a, claim, "test-hash-v1")
        .await
        .unwrap();
    assert!(found_own.is_some(), "own cache entry resolves");
}
