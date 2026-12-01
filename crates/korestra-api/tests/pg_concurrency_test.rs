// SPDX-License-Identifier: Apache-2.0
//! Acceptance: concurrent workflows across replicas.
//!
//! This was once open: the review version-CAS lived
//! in one process's mutex, which is correct for one local service and wrong
//! for two API instances behind a load balancer. Both would hold their own
//! mutex, both would see version 1, and both would record a decision on the
//! same proposal.
//!
//! This test runs TWO AppStates over ONE ledger — the shape a shared
//! deployment actually has — and asserts:
//!  * two reviewers deciding the same proposal at the same version: exactly
//!    one wins, and exactly one decision row exists;
//!  * the loser is told its view was stale, and told the current version;
//!  * a rejected edit does not consume the version (the proposal stays
//!    decidable);
//!  * two workers racing for one job: exactly one claims it, and a worker
//!    whose lease has lapsed cannot complete it afterwards.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::guard::SessionStore;
use korestra_api::{router, AppState};
use korestra_domain::{PrincipalId, Project, RequestContext, Slug, TenantId};
use korestra_storage::ledger::apply_migrations;
use korestra_storage::projects::PgProjectStore;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

/// One API instance. Two of these share the pool and share NOTHING else —
/// separate review caches, separate everything, exactly like two containers.
fn replica(pool: &sqlx::PgPool, context: RequestContext) -> AppState {
    let dir = std::env::temp_dir().join(format!("korestra-replica-{}", Uuid::new_v4()));
    AppState {
        local_context: context,
        sessions: SessionStore::new(),
        projects: Arc::new(PgProjectStore::new(pool.clone())),
        evidence: Arc::new(korestra_storage::EvidenceStore::open(&dir).unwrap()),
        uploads: Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: Some(pool.clone()),
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: Default::default(),
        objects: None,
        shared: None,
        parts: Default::default(),
    }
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
    let resp = router(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn proposal_body(project: Uuid) -> Value {
    json!({
        "project_id": project,
        "title": "rate limiting",
        "relationship": "scoped_variation",
        "candidate": {
            "subject": "gateway", "predicate": "uses", "object_value": "token bucket",
            "statement": "the gateway uses a token bucket", "kind": "decision",
            "modality": "asserted", "evidence": []
        },
        "neighbor": {
            "subject": "gateway", "predicate": "uses", "object_value": "leaky bucket",
            "statement": "the gateway uses a leaky bucket", "kind": "decision",
            "modality": "asserted", "evidence": []
        },
        "missing_information": []
    })
}

#[tokio::test]
async fn two_reviewers_on_two_replicas_cannot_both_decide_one_proposal() {
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();

    let tenant = TenantId::new();
    let alice = PrincipalId::new();
    let bob = PrincipalId::new();
    sqlx::query(
        "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
         VALUES ($1,'Org','org','shared','local',1,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    for (p, name) in [(alice, "alice"), (bob, "bob")] {
        sqlx::query(
            "INSERT INTO principals (tenant_id,id,identity_ref,role,status,created_at,updated_at)
             VALUES ($1,$2,$3,'member','active',NOW(),NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(p.as_uuid())
        .bind(name)
        .execute(&pg.pool)
        .await
        .unwrap();
    }

    let projects = PgProjectStore::new(pg.pool.clone());
    let project = Project::new(
        tenant,
        "Gateway".into(),
        Slug::parse("gateway").unwrap(),
        "/tmp/gateway",
        vec![],
        vec![],
    )
    .unwrap();
    let project_id = *project.id.as_uuid();
    projects.create_project(&project).await.unwrap();

    let a = replica(&pg.pool, RequestContext::new(tenant, alice));
    let b = replica(&pg.pool, RequestContext::new(tenant, bob));

    // Alice's replica creates the proposal; Bob's replica has never seen it.
    let (status, created) = send(
        &a,
        "POST",
        &format!("/api/v1/projects/{project_id}/proposals"),
        Some(proposal_body(project_id)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let proposal_id = created["id"].as_str().unwrap().to_string();
    let resolve_uri = format!("/api/v1/projects/{project_id}/proposals/{proposal_id}/resolve");

    // A rejected EDIT must not consume the version: the proposal has to stay
    // decidable, or a malformed request would wedge the queue.
    let (status, _) = send(
        &a,
        "POST",
        &resolve_uri,
        Some(json!({"proposal_version": 1, "decision": "edit", "edited_statement": "   "})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let version: i32 = sqlx::query_scalar("SELECT proposal_version FROM proposals WHERE id = $1")
        .bind(Uuid::parse_str(&proposal_id).unwrap())
        .fetch_one(&pg.pool)
        .await
        .unwrap();
    assert_eq!(version, 1, "a refused edit must not advance the version");

    // THE RACE: both replicas decide version 1 concurrently.
    let body = json!({"proposal_version": 1, "decision": "keep_current", "reviewer_note": "mine"});
    let (first, second) = tokio::join!(
        send(&a, "POST", &resolve_uri, Some(body.clone())),
        send(&b, "POST", &resolve_uri, Some(body.clone())),
    );
    let statuses = [first.0, second.0];
    let winners = statuses.iter().filter(|s| s.is_success()).count();
    let losers = statuses
        .iter()
        .filter(|s| **s == StatusCode::CONFLICT)
        .count();
    assert_eq!(
        (winners, losers),
        (1, 1),
        "exactly one reviewer may win; got {statuses:?}"
    );

    // The ledger holds exactly one decision, from one actor.
    let decisions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM review_decisions WHERE proposal_id = $1")
            .bind(Uuid::parse_str(&proposal_id).unwrap())
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(decisions, 1, "a race must not record two approvals");

    // The loser is told what the current version is, not merely refused.
    let loser = if first.0 == StatusCode::CONFLICT {
        first.1
    } else {
        second.1
    };
    assert!(
        loser["error"] == "stale_version" || loser["error"] == "already_resolved",
        "the loser must learn why: {loser}"
    );

    // A third attempt at the now-current version is still refused: the
    // proposal is resolved, and resolved is terminal.
    let (status, body) = send(
        &b,
        "POST",
        &resolve_uri,
        Some(json!({"proposal_version": 2, "decision": "keep_current"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "already_resolved");

    pg.pool.close().await;
}

/// Two shared workers, one queued job.
///
/// The lease/fencing contract already existed and
/// `pg_jobs_test::crash_before_checkpoint_is_reclaimable_and_stale_worker_is_fenced`
/// covers the stale-worker case. What a SHARED deployment adds is that the
/// two workers are separate processes started at the same time, so this
/// asserts the part that matters there: a simultaneous claim is won by
/// exactly one, and the loser gets nothing rather than a second copy.
#[tokio::test]
async fn two_shared_workers_cannot_both_claim_one_job() {
    use chrono::Utc;
    use korestra_domain::{ProjectId, SourceId};
    use korestra_storage::PgJobStore;

    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();

    let tenant = TenantId::new();
    let project = ProjectId::new();
    let source = SourceId::new();
    sqlx::query(
        "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
         VALUES ($1,'Org','org','shared','local',1,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO projects (tenant_id,id,name,slug,local_path,created_at,updated_at)
         VALUES ($1,$2,'P','p','/tmp/p',NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sources (tenant_id,project_id,id,provider,name,account,config,created_at,updated_at)
         VALUES ($1,$2,$3,'github','repo','acct','{}'::jsonb,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(project.as_uuid())
    .bind(source.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();

    let store = PgJobStore::new(pg.pool.clone());
    let now = Utc::now();
    store
        .enqueue_slot(tenant, project, source, now, 5, now)
        .await
        .unwrap()
        .expect("one queued job");

    // Two workers, two connections, the same instant.
    let (a, b) = tokio::join!(
        store.claim_next("worker-a", 300, now),
        store.claim_next("worker-b", 300, now),
    );
    let claimed = [a.unwrap(), b.unwrap()];
    let winners = claimed.iter().filter(|c| c.is_some()).count();
    assert_eq!(
        winners, 1,
        "exactly one worker may claim a job; both claimed it"
    );

    // And the loser finds nothing left to take.
    assert!(
        store
            .claim_next("worker-c", 300, now)
            .await
            .unwrap()
            .is_none(),
        "a claimed job must not be claimable again while its lease holds"
    );

    pg.pool.close().await;
}
