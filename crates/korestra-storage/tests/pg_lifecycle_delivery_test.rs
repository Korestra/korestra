// SPDX-License-Identifier: Apache-2.0
//! Delivery-time lifecycle enforcement.
//!
//! Acceptance under test:
//! - "delete invalidates derivatives": after a project is deleted, the
//!   answer/citation path must stop delivering its content on the NEXT call,
//!   without waiting for evidence purge, release re-staging or editorial
//!   review. Dropping the FTS projection is not sufficient on its own —
//!   the authorization recheck at delivery is what has to refuse.
//! - "cached chat leak" (negative case): an answer produced BEFORE the
//!   deletion must not be reproducible afterwards. Turn 1 succeeds; turn 2
//!   with the identical query abstains. This is the stale-chat/cache leak
//!   the contract forbids.
//! - Archiving, by contrast, must NOT suppress delivery: archiving stops
//!   collection, it does not hide already-approved history.

use korestra_domain::*;
use korestra_storage::answer::{AnswerQuery, AnswerService};
use korestra_storage::lifecycle::ProjectLifecycleService;

use sqlx::PgPool;
use uuid::Uuid;

mod harness {
    include!("pg_retrieval_harness.rs");
}
use harness::TempPostgres;

async fn setup() -> (
    TempPostgres,
    AnswerService,
    TenantId,
    PrincipalId,
    ProjectId,
) {
    let pg = TempPostgres::start().await.expect("start postgres");
    korestra_storage::ledger::run_embedded_migrations(&pg.pool)
        .await
        .expect("migrate");
    let tenant = TenantId::new();
    let principal = PrincipalId::new();
    sqlx::query("INSERT INTO tenants (id, name, slug, mode, created_at, updated_at) VALUES ($1,'t','t','local',NOW(),NOW())")
        .bind(*tenant.as_uuid()).execute(&pg.pool).await.unwrap();
    sqlx::query("INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at) VALUES ($1,$2,'r','owner','active',NOW(),NOW())")
        .bind(*tenant.as_uuid()).bind(*principal.as_uuid()).execute(&pg.pool).await.unwrap();
    let proj = ProjectId::new();
    sqlx::query(
        "INSERT INTO projects (tenant_id, id, name, slug, local_path, inclusion_patterns, exclusion_patterns, archived, settings_version, created_at, updated_at)
         VALUES ($1,$2,'p','p','/tmp/kilo/lifecycle','[]','[]',false,1,NOW(),NOW())",
    )
    .bind(*tenant.as_uuid()).bind(*proj.as_uuid()).execute(&pg.pool).await.unwrap();
    let service = AnswerService::new(pg.pool.clone());
    (pg, service, tenant, principal, proj)
}

async fn seed_claim(
    pool: &PgPool,
    tenant: &TenantId,
    principal: &PrincipalId,
    proj: &ProjectId,
    subject: &str,
    predicate: &str,
    object_value: &str,
) -> Uuid {
    let claim = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate, object_value, kind, modality, scope, status, recorded_at, created_at, updated_at)
         VALUES ($1,$2,$3,1,$4,$5,$6,'decision','asserted','project','approved',NOW(),NOW(),NOW())",
    )
    .bind(*tenant.as_uuid()).bind(*proj.as_uuid()).bind(claim)
    .bind(subject).bind(predicate).bind(object_value)
    .execute(pool).await.unwrap();
    sqlx::query(
        "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject, predicate, object_value, kind, modality, scope, review_status, lifecycle, dispute, support, effective_from, effective_to, applied_at, known_at, recorded_by, evidence_revision_ids)
         VALUES ($1,$2,$3,1,$4,$5,$6,'decision','asserted','project','approved','current','clear','supported',NOW(),NULL,NULL,NOW(),$7,'[]'::jsonb)",
    )
    .bind(*tenant.as_uuid()).bind(*proj.as_uuid()).bind(claim)
    .bind(subject).bind(predicate).bind(object_value)
    .bind(*principal.as_uuid())
    .execute(pool).await.unwrap();
    claim
}

#[tokio::test]
async fn deleting_a_project_suppresses_the_next_answer_turn() {
    let (pg, service, tenant, principal, proj) = setup().await;
    seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "payments gateway",
        "uses",
        "token bucket",
    )
    .await;
    let lifecycle = ProjectLifecycleService::new(pg.pool.clone());
    let ctx = RequestContext::new(tenant, principal);

    // Turn 1: the content is deliverable.
    let q = AnswerQuery::new(ctx, proj, "payments gateway");
    let first = service.answer(&q).await.expect("turn 1 answers");
    assert!(
        !first.abstained && !first.sentences.is_empty(),
        "turn 1 must deliver the approved claim: {first:?}"
    );

    // The owner deletes the project.
    lifecycle
        .delete(tenant, proj, "owner", "lifecycle delivery test")
        .await
        .expect("delete succeeds");

    // Turn 2: IDENTICAL query. Nothing may be delivered — this is the
    // cached/stale chat leak case.
    let second = service
        .answer(&q)
        .await
        .expect("turn 2 still returns a result");
    assert!(
        second.abstained,
        "a deleted project must abstain, not serve prior content: {second:?}"
    );
    assert!(
        second.sentences.is_empty(),
        "no sentences may survive deletion: {:?}",
        second.sentences
    );
    let reason = second.abstention_reason.unwrap_or_default();
    assert!(
        reason.contains("deleted"),
        "abstention must name the lifecycle cause honestly, got {reason:?}"
    );
}

#[tokio::test]
async fn archiving_does_not_suppress_delivery() {
    // Negative case for the guard itself: archiving stops COLLECTION. If it
    // also silently hid approved history, the guard would be wrong.
    let (pg, service, tenant, principal, proj) = setup().await;
    seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "billing service",
        "uses",
        "idempotency keys",
    )
    .await;
    let lifecycle = ProjectLifecycleService::new(pg.pool.clone());
    lifecycle
        .archive(tenant, proj, "owner", "pausing collection")
        .await
        .expect("archive succeeds");

    let ctx = RequestContext::new(tenant, principal);
    let q = AnswerQuery::new(ctx, proj, "billing service");
    let ans = service.answer(&q).await.expect("archived project answers");
    assert!(
        !ans.abstained && !ans.sentences.is_empty(),
        "archived projects keep serving approved history: {ans:?}"
    );
}

#[tokio::test]
async fn deleted_project_is_refused_by_search_and_history_surfaces() {
    // Delivery suppression must hold on EVERY read surface, not just the
    // answer route. Search (which MCP `korestra_search` reaches) and the
    // why/history timeline are separate code paths and are checked here.
    let (pg, service, tenant, principal, proj) = setup().await;
    let claim = seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "search surface",
        "uses",
        "postgres fts",
    )
    .await;
    let ctx = RequestContext::new(tenant, principal);
    let retrieval = korestra_storage::RetrievalService::new(pg.pool.clone());

    // Before deletion both surfaces serve the claim.
    let q = RetrievalQuery::new(ctx, proj);
    let before = retrieval.structured_search(&q).await.expect("search works");
    assert!(
        !before.items.is_empty(),
        "structured search returns the approved claim before deletion"
    );
    let hist_before = service
        .why_timeline(&ctx, proj, ClaimId::from_uuid(claim))
        .await
        .expect("timeline works");
    assert!(
        !hist_before.is_empty(),
        "timeline populated before deletion"
    );

    ProjectLifecycleService::new(pg.pool.clone())
        .delete(tenant, proj, "owner", "multi-surface suppression test")
        .await
        .expect("delete succeeds");

    // After deletion NEITHER surface may serve it.
    let after = retrieval
        .structured_search(&q)
        .await
        .expect("search still returns a result object");
    assert!(
        after.items.is_empty(),
        "structured search must not serve a deleted project: {:?}",
        after.items
    );
    let hist_after = service
        .why_timeline(&ctx, proj, ClaimId::from_uuid(claim))
        .await
        .expect("timeline still returns a result object");
    assert!(
        hist_after.is_empty(),
        "why/history must not serve a deleted project: {hist_after:?}"
    );
}

#[tokio::test]
async fn rebuilding_projections_cannot_resurrect_a_deleted_project() {
    // Deletion drops the rebuildable FTS projection, but `claim_history` is
    // retained by design. Anything that re-derives the projection must refuse
    // for a deleted project, or "delete invalidates derivatives" is only true
    // until the next rebuild. (`korestra search` calls rebuild_fts before
    // searching, so this is a reachable path, not a theoretical one.)
    let (pg, _service, tenant, principal, proj) = setup().await;
    seed_claim(
        &pg.pool,
        &tenant,
        &principal,
        &proj,
        "rebuild surface",
        "uses",
        "projection",
    )
    .await;
    let retrieval = korestra_storage::RetrievalService::new(pg.pool.clone());
    retrieval
        .rebuild_fts(tenant, proj)
        .await
        .expect("rebuild while active");
    let before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM claim_fts WHERE tenant_id=$1 AND project_id=$2")
            .bind(*tenant.as_uuid())
            .bind(*proj.as_uuid())
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert!(before > 0, "an active project projects normally");

    ProjectLifecycleService::new(pg.pool.clone())
        .delete(tenant, proj, "owner", "rebuild resurrection test")
        .await
        .expect("delete succeeds");

    // A rebuild after deletion must not repopulate the projection.
    let _ = retrieval.rebuild_fts(tenant, proj).await;
    let after: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM claim_fts WHERE tenant_id=$1 AND project_id=$2")
            .bind(*tenant.as_uuid())
            .bind(*proj.as_uuid())
            .fetch_one(&pg.pool)
            .await
            .unwrap();
    assert_eq!(
        after, 0,
        "rebuilding must not resurrect a deleted project's projection"
    );
}
