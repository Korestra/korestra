// SPDX-License-Identifier: Apache-2.0
//! Review decisions once lived only in process memory.
//!
//! The Knowledge Delta routes operated on an in-memory `ReviewStore`. The
//! proposals a reviewer worked through, and the decisions they recorded —
//! the human approvals this product exists to protect — were lost when the
//! service restarted, and never reached `proposals` / `review_decisions`,
//! which the SQL ledger already defines and which the backup dutifully
//! archives (empty). "SQL ledger is canonical" did not hold for the review
//! surface.
//!
//! Acceptance under test, with a real ledger configured:
//! - a created proposal is durable; a RESTARTED service still shows it;
//! - a decision writes a `review_decisions` row naming the actor and the
//!   exact version it acted on, and transitions the stored proposal;
//! - a stale version is refused AND records no decision (no silent
//!   auto-approval, no half-written history);
//! - a batch containing an unresolved conflict refuses the WHOLE batch and
//!   writes nothing.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::path::PathBuf;
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::guard::SessionStore;
use korestra_api::{router, AppState};
use korestra_domain::{PrincipalId, Project, RequestContext, Slug, Tenant, TenantId};
use korestra_storage::ledger::{apply_migrations, PgLedgerStore};
use korestra_storage::projects::PgProjectStore;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

async fn send(
    state: &AppState,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match &body {
            Some(b) => Body::from(b.to_string()),
            None => Body::empty(),
        })
        .unwrap();
    let response = router(state.clone()).oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A fresh AppState on the same pool and identity: this is what a service
/// RESTART looks like — a brand-new, empty in-process review store.
fn state_for(pool: &sqlx::PgPool, context: RequestContext) -> AppState {
    let dir = std::env::temp_dir().join(format!(
        "korestra-review-durability-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    AppState {
        local_context: context,
        sessions: SessionStore::new(),
        projects: std::sync::Arc::new(PgProjectStore::new(pool.clone())),
        evidence: std::sync::Arc::new(
            korestra_storage::EvidenceStore::open(&dir).expect("evidence"),
        ),
        uploads: std::sync::Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: Some(pool.clone()),
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: korestra_api::maintenance::MaintenanceConfig::default(),
        objects: None,
        shared: None,
        parts: Default::default(),
    }
}

fn proposal_body(project: Uuid, relationship: &str, subject: &str) -> Value {
    json!({
        "project_id": project,
        "title": format!("{subject} changed"),
        "relationship": relationship,
        "candidate": {
            "subject": subject,
            "predicate": "uses",
            "object_value": "token bucket",
            "statement": format!("{subject} uses token bucket"),
            "kind": "decision",
            "modality": "asserted",
            "evidence": [{"revision_id": "rev-1", "locator": "doc#1", "quote": "token bucket"}]
        },
        "neighbor": {
            "subject": subject,
            "predicate": "uses",
            "object_value": "leaky bucket",
            "statement": format!("{subject} uses leaky bucket"),
            "kind": "decision",
            "modality": "asserted",
            "evidence": [{"revision_id": "rev-0", "locator": "doc#0", "quote": "leaky bucket"}]
        },
        "missing_information": []
    })
}

struct World {
    _pg: TempPostgres,
    state: AppState,
    context: RequestContext,
    project: Uuid,
}

async fn seed() -> World {
    let pg = TempPostgres::start().await.expect("throwaway postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .expect("migrations");

    let tenant = TenantId::new();
    let principal = PrincipalId::new();
    PgLedgerStore::new(pg.pool.clone())
        .create_tenant(
            &Tenant::new(
                tenant,
                "Review Tenant".into(),
                Slug::parse(&format!("rv-{}", &tenant.to_string()[..8])).unwrap(),
                None,
                None,
            )
            .unwrap(),
        )
        .await
        .expect("tenant");
    sqlx::query(
        "INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at)
         VALUES ($1,$2,'local:owner','owner','active',NOW(),NOW())",
    )
    .bind(*tenant.as_uuid())
    .bind(*principal.as_uuid())
    .execute(&pg.pool)
    .await
    .expect("principal");

    let context = RequestContext::new(tenant, principal);
    let state = state_for(&pg.pool, context);
    let project = Project::new(
        tenant,
        "Review Project".into(),
        Slug::parse("review-project").unwrap(),
        "/srv/review",
        vec![],
        vec![],
    )
    .unwrap();
    state
        .projects
        .create_project(&project)
        .await
        .expect("project");

    World {
        _pg: pg,
        state,
        context,
        project: *project.id.as_uuid(),
    }
}

async fn decision_count(state: &AppState) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM review_decisions")
        .fetch_one(state.pg.as_ref().unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn review_decisions_survive_a_restart_and_a_refusal_writes_nothing() {
    let w = seed().await;
    let pool = w.state.pg.clone().unwrap();

    // A benign proposal and a conflicting one.
    let (status, benign) = send(
        &w.state,
        "POST",
        &format!("/api/v1/projects/{}/proposals", w.project),
        Some(proposal_body(
            w.project,
            "scoped_variation",
            "billing export",
        )),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "proposal created: {benign}");
    let benign_id = benign["id"].as_str().unwrap().to_string();

    let (status, conflict) = send(
        &w.state,
        "POST",
        &format!("/api/v1/projects/{}/proposals", w.project),
        Some(proposal_body(
            w.project,
            "contradiction",
            "payments gateway",
        )),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "proposal created: {conflict}");
    let conflict_id = conflict["id"].as_str().unwrap().to_string();

    // Durable immediately: the queue is not a process-lifetime artifact.
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM proposals WHERE project_id = $1")
        .bind(w.project)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 2, "proposals are recorded in the canonical ledger");

    // A RESTART: new process, empty in-memory store, same ledger.
    let restarted = state_for(&pool, w.context);
    let (status, delta) = send(
        &restarted,
        "GET",
        &format!("/api/v1/projects/{}/delta", w.project),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delta after restart: {delta}");
    let ids: Vec<String> = delta["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .flat_map(|g| g["items"].as_array().cloned().unwrap_or_default())
        .map(|i| i["id"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        ids.contains(&benign_id) && ids.contains(&conflict_id),
        "a restarted service still shows the pending review work: {delta}"
    );

    // Negative first: a stale version is refused and records NO decision.
    let before = decision_count(&restarted).await;
    let (status, body) = send(
        &restarted,
        "POST",
        &format!(
            "/api/v1/projects/{}/proposals/{benign_id}/resolve",
            w.project
        ),
        Some(json!({"proposal_version": 99, "decision": "keep_current"})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "stale version refused: {body}"
    );
    assert_eq!(
        decision_count(&restarted).await,
        before,
        "a refused decision writes no history"
    );

    // Negative: a batch containing an unresolved conflict refuses entirely.
    let (status, body) = send(
        &restarted,
        "POST",
        &format!("/api/v1/projects/{}/review/batch", w.project),
        Some(json!({
            "decision": "approve",
            "items": [
                {"proposal_id": benign_id, "proposal_version": 1},
                {"proposal_id": conflict_id, "proposal_version": 1}
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "batch refused: {body}");
    assert_eq!(
        decision_count(&restarted).await,
        before,
        "a refused batch writes nothing at all"
    );
    let still_open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM proposals WHERE project_id = $1 AND status = 'open'",
    )
    .bind(w.project)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(still_open, 2, "nothing was half-approved");

    // The real decision: recorded in the ledger with actor and version.
    let (status, body) = send(
        &restarted,
        "POST",
        &format!(
            "/api/v1/projects/{}/proposals/{benign_id}/resolve",
            w.project
        ),
        Some(json!({
            "proposal_version": 1,
            "decision": "keep_current",
            "reviewer_note": "current wording is right"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "resolve accepted: {body}");

    let (actor, version, action): (Uuid, i32, String) = sqlx::query_as(
        "SELECT actor_id, proposal_version, action FROM review_decisions WHERE proposal_id = $1",
    )
    .bind(Uuid::parse_str(&benign_id).unwrap())
    .fetch_one(&pool)
    .await
    .expect("the decision is in the ledger");
    assert_eq!(
        actor,
        *w.context.principal_id.as_uuid(),
        "the decision names the principal that made it"
    );
    assert_eq!(version, 1, "it records the exact version acted on");
    assert_eq!(action, "keep_current");

    let status_now: String = sqlx::query_scalar("SELECT status FROM proposals WHERE id = $1")
        .bind(Uuid::parse_str(&benign_id).unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status_now, "resolved", "the stored proposal moved with it");

    // A second restart sees the decision, not an open item.
    let restarted_again = state_for(&pool, w.context);
    let (_, delta) = send(
        &restarted_again,
        "GET",
        &format!("/api/v1/projects/{}/delta", w.project),
        None,
    )
    .await;
    let resolved_shown = delta["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .flat_map(|g| g["items"].as_array().cloned().unwrap_or_default())
        .any(|i| i["id"] == json!(benign_id) && i["status"] == json!("resolved"));
    assert!(
        resolved_shown,
        "the recorded decision survives a restart: {delta}"
    );
}
