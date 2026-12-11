// SPDX-License-Identifier: Apache-2.0
//! A finding of a review:
//! the read-only MCP tool `korestra_search` POSTs to
//! `/api/v1/projects/{id}/search`, a route registered on NEITHER router.
//! The tool has therefore never returned a result — it fails closed, which
//! is safe but means "CLI, REST and MCP read the same authorized services"
//! was not true for search.
//!
//! Acceptance under test: the search route exists on BOTH routers, answers
//! from the SAME authorized retrieval service the CLI uses, and carries the
//! authorization rules that service owes:
//! - accepted-current by default; pending only on explicit opt-in, labeled;
//! - a deleted project delivers nothing (tombstone suppression);
//! - an unknown or other-tenant project is 404, never an existence leak.
//!
//! Real PostgreSQL: the FTS projection and the lifecycle tombstone are SQL.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::path::PathBuf;
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::guard::SessionStore;
use korestra_api::{local_router, router, AppState};
use korestra_domain::{PrincipalId, ProjectId, RequestContext, TenantId};
use korestra_storage::ledger::apply_migrations;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

async fn send(state: &AppState, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router(state.clone()).oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

struct World {
    _pg: TempPostgres,
    state: AppState,
    project: Uuid,
    deleted_project: Uuid,
}

/// One tenant, two projects. Project A holds an approved claim and a pending
/// one; project B is deleted after being seeded, so "nothing is delivered"
/// is a claim about suppression and not about an empty table.
async fn seed() -> World {
    let pg = TempPostgres::start().await.expect("throwaway postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("migrations");

    let tenant = TenantId::new();
    let principal = PrincipalId::new();
    sqlx::query(
        "INSERT INTO tenants (id, name, slug, mode, created_at, updated_at)
         VALUES ($1,'search','search','local',NOW(),NOW())",
    )
    .bind(*tenant.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at)
         VALUES ($1,$2,'local-owner','owner','active',NOW(),NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(*principal.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();

    let project = Uuid::new_v4();
    let deleted_project = Uuid::new_v4();
    for (id, slug) in [(project, "live"), (deleted_project, "gone")] {
        sqlx::query(
            "INSERT INTO projects (tenant_id, id, name, slug, local_path, inclusion_patterns, exclusion_patterns, archived, settings_version, created_at, updated_at)
             VALUES ($1,$2,$3,$3,'/tmp/search','[]','[]',false,1,NOW(),NOW())",
        )
        .bind(*tenant.as_uuid())
        .bind(id)
        .bind(slug)
        .execute(&pg.pool)
        .await
        .unwrap();
    }

    // (project, subject, predicate, object, review_status)
    let rows: Vec<(Uuid, &str, &str, &str, &str)> = vec![
        (
            project,
            "payments gateway",
            "uses",
            "token bucket throttling",
            "approved",
        ),
        (
            project,
            "payments gateway",
            "will use",
            "leaky bucket throttling",
            "pending",
        ),
        (
            deleted_project,
            "payments gateway",
            "uses",
            "token bucket throttling",
            "approved",
        ),
    ];
    for (proj, subject, predicate, object, review) in rows {
        let claim = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate, object_value, kind, modality, scope, status, recorded_at, created_at, updated_at)
             VALUES ($1,$2,$3,1,$4,$5,$6,'decision','asserted','project',$7,NOW(),NOW(),NOW())",
        )
        .bind(*tenant.as_uuid())
        .bind(proj)
        .bind(claim)
        .bind(subject)
        .bind(predicate)
        .bind(object)
        .bind(review)
        .execute(&pg.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject, predicate, object_value, kind, modality, scope, review_status, lifecycle, dispute, support, effective_from, effective_to, applied_at, known_at, recorded_by, evidence_revision_ids)
             VALUES ($1,$2,$3,1,$4,$5,$6,'decision','asserted','project',$7,'current','clear','supported',NOW(),NULL,NULL,NOW(),$8,'[]'::jsonb)",
        )
        .bind(*tenant.as_uuid())
        .bind(proj)
        .bind(claim)
        .bind(subject)
        .bind(predicate)
        .bind(object)
        .bind(review)
        .bind(*principal.as_uuid())
        .execute(&pg.pool)
        .await
        .unwrap();
    }

    let dir = std::env::temp_dir().join(format!(
        "korestra-search-route-evidence-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let state = AppState {
        local_context: RequestContext::new(tenant, principal),
        sessions: SessionStore::new(),
        projects: std::sync::Arc::new(korestra_storage::PgProjectStore::new(pg.pool.clone())),
        evidence: std::sync::Arc::new(
            korestra_storage::EvidenceStore::open(&dir).expect("evidence"),
        ),
        uploads: std::sync::Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: Some(pg.pool.clone()),
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: korestra_api::maintenance::MaintenanceConfig::default(),
        objects: None,
        shared: None,
        parts: Default::default(),
    };

    // Suppress project B exactly as the product does it.
    korestra_storage::lifecycle::ProjectLifecycleService::new(pg.pool.clone())
        .delete(
            tenant,
            ProjectId::from_uuid(deleted_project),
            "test",
            "seeded as deleted",
        )
        .await
        .expect("delete");

    World {
        _pg: pg,
        state,
        project,
        deleted_project,
    }
}

#[tokio::test]
async fn search_route_answers_from_the_authorized_service_on_both_routers() {
    let w = seed().await;

    // Default universe: approved + current only.
    let (status, body) = send(
        &w.state,
        &format!("/api/v1/projects/{}/search", w.project),
        json!({"query": "throttling", "limit": 20}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "search answers: {body}");
    let items = body["items"].as_array().expect("items array");
    assert!(!items.is_empty(), "the approved claim is findable: {body}");
    assert!(
        items
            .iter()
            .all(|i| i["review_status"] == json!("approved")),
        "default search never returns pending rows: {body}"
    );
    assert!(
        items
            .iter()
            .any(|i| i["object_value"] == json!("token bucket throttling")),
        "the approved claim is the one returned: {body}"
    );

    // Pending is an explicit opt-in and stays labeled.
    let (status, body) = send(
        &w.state,
        &format!("/api/v1/projects/{}/search", w.project),
        json!({"query": "throttling", "include_pending": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "pending opt-in: {body}");
    let items = body["items"].as_array().expect("items array");
    let pending: Vec<&Value> = items
        .iter()
        .filter(|i| i["review_status"] == json!("pending"))
        .collect();
    assert_eq!(
        pending.len(),
        1,
        "the pending claim appears ONLY on explicit opt-in, labeled: {body}"
    );

    // Deletion suppresses delivery: the project is gone, its search included,
    // and the rows are still in the ledger.
    let (status, body) = send(
        &w.state,
        &format!("/api/v1/projects/{}/search", w.deleted_project),
        json!({"query": "throttling"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a deleted project is gone: {body}"
    );
    assert!(
        body["items"].is_null(),
        "a deleted project delivers nothing: {body}"
    );
    let retained: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM claim_history WHERE project_id = $1")
            .bind(w.deleted_project)
            .fetch_one(w.state.pg.as_ref().unwrap())
            .await
            .unwrap();
    assert_eq!(
        retained, 1,
        "history is retained, only delivery is suppressed"
    );

    // Unknown project: not found, never an existence leak.
    let (status, _) = send(
        &w.state,
        &format!("/api/v1/projects/{}/search", Uuid::new_v4()),
        json!({"query": "throttling"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Bounded: an out-of-range limit is refused, not silently clamped.
    let (status, _) = send(
        &w.state,
        &format!("/api/v1/projects/{}/search", w.project),
        json!({"query": "throttling", "limit": 5000}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The guarded router is the one the local service actually serves. A
    // route only on the test router would 404 in production — exactly the
    // defect this test was written for.
    let guarded = local_router(w.state.clone(), 8788)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/projects/{}/search", w.project))
                .header("content-type", "application/json")
                .body(Body::from(json!({"query": "throttling"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(
        guarded.status(),
        StatusCode::NOT_FOUND,
        "the route is registered on the guarded router too (401 without a session is expected)"
    );
}
